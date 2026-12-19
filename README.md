# WebSnap

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/readme/banner-dark.png">
  <img alt="websnap. Ship the change. Not the application. An open-source incremental software distribution engine: transfer what changed, reconstruct what is needed, and verify every release." src="site/readme/banner-light.png" width="880">
</picture>

**Ship the change. Not the application.**

WebSnap is an open-source incremental software distribution engine. Transfer
what changed, reconstruct what is needed, and verify every release.

It packages application build artifacts as content-addressed snapshots. A
destination receives only the content it does not already have, checks every
byte, and switches to the new release atomically.

- Transfer only missing application content, reusing anything the destination
  holds from any earlier release, with no patch chains.
- Restore verified artifacts: every object is checked against its BLAKE3
  identity before it is written, and outputs are published atomically.
- Use your existing build and deployment workflow: a CLI, a Rust library, a
  Node.js SDK, Vite and Next.js integrations, a GitHub Action, and a
  container image with recipes for GitLab CI, Bitbucket, CircleCI, Jenkins,
  Azure Pipelines and Buildkite.

WebSnap is at version 0.1.0. The snapshot and transfer formats are specified
in [`spec/`](spec/) and versioned.

## Installation

No binary release has been published yet. Build the CLI from source with a
Rust toolchain:

```sh
cargo install --git https://github.com/mgshuheb/websnap websnap-cli
```

Each GitHub release will attach prebuilt binaries for Linux (x86-64, ARM64),
macOS (x86-64, ARM64) and Windows (x86-64) together with `SHA256SUMS`, SBOMs
and build provenance. The Node.js SDK and integrations, `@websnap/core`,
`@websnap/vite`, `@websnap/nextjs`, `@websnap/webpack` and
`@websnap/frameworks`, will be published to npm with
prebuilt native binaries that need no Rust toolchain; until then, use them
from a checkout of this repository. Python wheels for the same platforms are
built with each release; until they are on PyPI, install the Python package
from source (this needs a Rust toolchain):

```sh
pip install "websnap @ git+https://github.com/mgshuheb/websnap.git#subdirectory=python"
```

The Go package and the Ruby gem drive the CLI and need nothing else:
`go get github.com/mgshuheb/websnap/go@main`, or in a Gemfile,
`gem "websnap", git: "https://github.com/mgshuheb/websnap", glob: "ruby/websnap.gemspec"`.

## Quick start

```sh
npm run build                                  # your normal build
websnap pack dist --name web                   # snapshot it
websnap push web ssh://deploy@host/srv/app --activate
```

The destination needs `websnap` on its `PATH` (or set
`WEBSNAP_REMOTE_COMMAND`). It keeps a content store and one directory per
release under `/srv/app`, and `/srv/app/current` points at the active one
(`/srv/app/previous` at the one it replaced). `websnap current --root
/srv/app` prints both.
After the next build, `push` sends only new content:

```sh
npm run build && websnap pack dist --name web
websnap push web ssh://deploy@host/srv/app --activate
websnap rollback --root /srv/app               # on the server: previous release
```

This is real output from the [Vite example](examples/vite-react) after a
one-line source edit: the bundler renamed four files, and the server already
held everything else.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/readme/terminal-dark.png">
  <img alt="Output of websnap pack and websnap push --activate for the next release of the Vite example: 1.22 MiB artifact, 1.13 MiB reused, 28.72 KiB sent in 5 objects, activated, verification passed." src="site/readme/terminal-light.png" width="720">
</picture>

Without a server process, publish a bundle to any static host and fetch it
with range requests, again downloading only missing objects:

```sh
websnap export web --output app.snap           # or a .snap.delta against older releases
websnap pull https://cdn.example.com/app.snap
websnap restore <snapshot> --output ./app
```

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/readme/how-dark.png">
  <img alt="pack splits files into content-addressed chunks; push sends only the chunks the server lacks; activate builds the release in staging and switches the current link with one rename." src="site/readme/how-light.png" width="880">
</picture>

1. `pack` walks the artifact, splits large files with content-defined
   chunking (FastCDC), stores each unique object once (zstd-compressed when
   that helps) and records the tree in a canonical manifest. The snapshot
   identity is the BLAKE3 hash of that tree: the same files produce the same
   identity on any machine, independent of timestamps.
2. `push` offers the snapshot; the receiver compares the manifest with its
   store and asks for exactly the objects it lacks. Manifests travel as
   deltas against releases the receiver already has. Interrupted transfers
   resume where they stopped.
3. The receiver verifies every object and builds the release in a staging
   directory while objects arrive, writing each file once its content is
   stored. It recycles the oldest kept release directory, rewriting only
   files that differ after re-hashing every file, and activates the release
   with an atomic rename.

## Capabilities

| | |
|---|---|
| Representations | `.snap.json` reference descriptors, `.snap` portable bundles, `.snap.delta` incremental bundles |
| Transports | local directories, SSH (system `ssh`), static HTTPS with range requests |
| Integrity | BLAKE3 identities, verification on every read, corruption detection and repair, atomic publication |
| Authenticity | Ed25519 signatures, trusted-key and required-signature policies |
| Retention | references, pins, history, garbage collection, rollback |
| Activation | atomic switch of a `current` link (a pointer file on Windows), instant rollback, server-side hooks before and after the switch, shared paths that outlive releases |
| Interfaces | CLI with JSON output and progress events, Rust crate, Node.js SDK with TypeScript types, Python package with type hints, Go package, Ruby gem, all with cancellation and progress |
| Distribution | Release roots over SSH or locally, fleets through an authenticated peer mesh (experimental), S3, MinIO and Azure buckets (R2, GCS and OCI registries experimental), local or mounted directories, any HTTPS server, Netlify, Vercel and Cloudflare Pages deployments (experimental), signed update channels for desktop apps |
| Integrations | Vite, webpack and Rspack plugins, Next.js standalone output, Astro/SvelteKit/Nuxt/React Router/Angular presets, a Rails preset and Capistrano plugin, generic Node.js applications, GitHub Action, container image and recipes for six other CI systems, Helm chart for Kubernetes, Ansible collection, Electron and Tauri update channels |

## Examples

### Signing

```sh
websnap key generate --output release.key      # keep this secret
websnap key public release.key                 # ed25519:...
websnap pack dist --name web --sign release.key
websnap pull ssh://ci@build/srv/artifacts web --trusted-key ed25519:...
```

### Node.js

```js
import { pack, push } from '@websnap/core'

const snap = await pack('./dist', { name: 'web', onProgress: (p) => console.log(p) })
const result = await push(snap.snapshot, 'ssh://deploy@host/srv/app', { activate: true })
console.log(`${result.payloadBytes} bytes sent, ${result.reusedBytes} reused`)
```

Errors are `WebSnapError` instances with a stable `code` such as
`WEBSNAP_INTEGRITY` or `WEBSNAP_NOT_FOUND`. Every operation accepts an
`AbortSignal`. `push` and `pull` also take buckets, and `sync` keeps a release
root at a bucket reference, as the CLI does.

### Python

```python
import websnap

snap = websnap.pack("dist", name="web", signing_key="release.key")
r = websnap.push("web", "s3://releases/shop")
print(f"{r['payload_bytes']} bytes sent, {r['reused_bytes']} reused")

# On a server: follow the reference, verifying the signature first.
websnap.sync("s3://releases/shop", "web", "/srv/shop", trusted_keys=["ed25519:..."], require_signature=True)
```

The package runs the same engine in-process. Operations release the GIL, and
Ctrl-C or a `CancelToken` cancels them cleanly. Results are typed dicts, and
errors are `WebSnapError` subclasses such as `IntegrityError` and
`AuthenticationError`. See [`python/`](python/README.md).

### Go

```go
var ws websnap.Client // websnap on PATH
snap, err := ws.Pack(ctx, "dist", &websnap.PackOptions{Name: "web", SigningKey: "release.key"})
r, err := ws.Push(ctx, "web", "s3://releases/shop", nil)

// On a server: follow the reference until ctx is cancelled.
err = ws.Follow(ctx, "s3://releases/shop", "web", "/srv/shop", 30*time.Second,
	&websnap.SyncOptions{TrustOptions: websnap.TrustOptions{TrustedKeys: []string{"ed25519:..."}, RequireSignature: true}},
	func(r *websnap.SyncResult) { log.Print("serving ", r.Snapshot) })
```

The package runs the `websnap` binary with argument lists and decodes its JSON
output into typed results. It needs no cgo. Cancelling the context stops the
command cleanly, and errors match sentinels such as `websnap.ErrIntegrity`
with `errors.Is`. See [`go/`](go/README.md).

### Ruby

```ruby
ws = Websnap::Client.new # websnap on PATH
snap = ws.pack("dist", name: "web", signing_key: "release.key")
ws.push("web", "s3://releases/shop")

# On a server: follow the reference until the token is cancelled.
stop = Websnap::Cancellation.new
ws.follow("s3://releases/shop", "web", root: "/srv/shop", every: 30, cancel: stop,
          trusted_keys: ["ed25519:..."], require_signature: true) { |r| puts "serving #{r[:snapshot]}" }
```

The gem is pure Ruby: it runs the `websnap` binary with argument lists and
returns its JSON output as Hashes. A `Websnap::Cancellation` or `timeout:`
stops a command cleanly, and errors are `Websnap::Error` subclasses such as
`IntegrityError` and `AuthenticationError`. See [`ruby/`](ruby/README.md).

### Vite

```js
// vite.config.js
import { defineConfig } from 'vite'
import websnap from '@websnap/vite'

export default defineConfig({
  plugins: [websnap({ push: process.env.DEPLOY_TARGET, activate: true })],
})
```

Without `push`, the plugin only snapshots the build output into the local
store; it never changes the output.

### Next.js

```js
// next.config.js
const { withWebSnap } = require('@websnap/nextjs')
module.exports = withWebSnap({})
```

```sh
next build
npx websnap-next . --push ssh://deploy@host/srv/app --activate
# on the server
node /srv/app/current/server.js
```

`websnap-next` completes the standalone output (`.next/static`, `public`) and
records the server entry and Node.js version in the descriptor. Native
dependencies must match the destination's platform.

### webpack and Rspack

```js
// webpack.config.js or rspack.config.js
const WebSnapPlugin = require('@websnap/webpack')

module.exports = {
  // ...
  plugins: [new WebSnapPlugin({ push: process.env.DEPLOY_TARGET, activate: true })],
}
```

The plugin snapshots `output.path` after a production build succeeds. It
skips development builds, watch-mode rebuilds (unless `watch: true`), builds
with errors, and any build run with `WEBSNAP_DISABLE=1`.

### Astro, SvelteKit, Nuxt, React Router and Angular

```sh
npm run build
npx websnap-framework . --push ssh://deploy@host/srv/app --activate
```

`websnap-framework` detects the framework from the project files (or takes
`--framework`) and snapshots its production output:

| Framework | Static output | Server output (entry) |
| --- | --- | --- |
| Astro | `dist/` | `dist/` with `@astrojs/node` (`server/entry.mjs`) |
| SvelteKit | `build/` with `adapter-static` | `build/` with `adapter-node` (`index.js`) |
| Nuxt | `.output/public` from `nuxi generate` | `.output/` (`server/index.mjs`) |
| React Router | `build/client` with `ssr: false` | `build/` (`server/index.js`) |
| Angular | `dist/<project>/browser` | `dist/<project>/` (`server/server.mjs`) |

Astro, SvelteKit and React Router server builds import packages from
`node_modules`, so the preset copies `package.json` and the lockfile into the
output and records the install command (for example `npm ci --omit=dev`) in
the descriptor. Run it in the release directory on the server; presets never
run it, or any other project code. Nuxt bundles its dependencies. From
JavaScript, `packFramework(dir, options)` does the same, and each preset is
also an adapter for `packArtifact`. React Router's server entry exports a
request handler rather than starting a server, so its descriptor also records
`start: npx react-router-serve server/index.js`.

CI builds the projects in `examples/frameworks` in both of their output modes
(Astro static and server, Angular browser and SSR, SvelteKit with
`adapter-node` and `adapter-static`, Nuxt as a server and with
`nuxi generate`, React Router with server rendering and as a SPA), pushes
each build into a release root, and serves the activated release
(`e2e/frameworks.sh`).

### Other Node.js applications and frameworks

`packArtifact(adapter, projectDir)` packs whatever an adapter reports. The
built-in `nodeAdapter({ dir: 'build' })` packs a prebuilt application
directory that already contains its production dependencies; it never runs
package scripts. An adapter is a plain object with an optional
`detect(projectDir)`, a required `artifact(projectDir)` that returns
`{ root, include?, exclude?, runtime? }`, and an optional `packed(result)`.
Adapters are always passed explicitly.

### GitHub Actions

```yaml
permissions:
  contents: read
steps:
  - uses: actions/checkout@v4
  - run: npm ci && npm run build
  - uses: actions/cache@v4               # optional: reuse content between runs
    with:
      path: ${{ runner.temp }}/websnap-store
      key: websnap-${{ github.sha }}
      restore-keys: websnap-
  - uses: mgshuheb/websnap/action@v0.1.0
    with:
      version: 0.1.0
      path: dist
      store: ${{ runner.temp }}/websnap-store
      signing-key: ${{ secrets.WEBSNAP_SIGNING_KEY }}
      output: app.snap
```

Hosted runners start with an empty store. Incremental transfer is decided by
the destination, so pushes stay incremental either way; caching the store only
avoids re-storing unchanged content during `pack`. The action's outputs are
`snapshot`, `pack-report` and `push-report` (JSON).

### Other CI systems

The container image runs `websnap-ci`, configured through environment
variables, in any CI system. For example, in GitLab CI:

```yaml
include:
  - remote: https://raw.githubusercontent.com/mgshuheb/websnap/v0.1.0/ci/gitlab/websnap.gitlab-ci.yml

deploy:
  extends: .websnap-deploy
  needs: [build]
  variables:
    WEBSNAP_PATH: dist
    WEBSNAP_DESTINATION: ssh://deploy@web1.example.com/srv/app
```

[`ci/`](ci) has recipes for GitLab CI, Bitbucket Pipelines, CircleCI,
Jenkins, Azure Pipelines and Buildkite, and shows how to prepare the server
so that its deploy key accepts only signed releases.

### Object storage

Publish to S3, Cloudflare R2, Google Cloud Storage, MinIO, Azure Blob
Storage or an OCI registry, and pull from the bucket or from any web server in front of it.
Each blob is its own object, so both directions move only what is missing:

```sh
# S3 and S3-compatible stores read the standard AWS_* variables;
# R2 and MinIO also set AWS_ENDPOINT_URL. GCS takes HMAC keys in the same
# variables, or an OAuth access token in GOOGLE_OAUTH_ACCESS_TOKEN, and
# always uses storage.googleapis.com (WEBSNAP_GCS_ENDPOINT for an emulator).
websnap push production s3://releases/shop
GOOGLE_OAUTH_ACCESS_TOKEN="$(gcloud auth print-access-token)" websnap push production gs://releases/shop
AZURE_STORAGE_SAS_TOKEN=... websnap push production azure://account/releases/shop

# An OCI registry (GHCR, Docker Hub, ECR, Harbor, registry:2): each object is
# a small tagged artifact. Credentials: WEBSNAP_OCI_USERNAME and
# WEBSNAP_OCI_PASSWORD (exchanged for a token when the registry asks), or
# WEBSNAP_OCI_TOKEN; anonymous otherwise. A token service on another domain
# than the registry's must be listed in WEBSNAP_OCI_TOKEN_HOSTS.
WEBSNAP_OCI_USERNAME=me WEBSNAP_OCI_PASSWORD=$GITHUB_TOKEN websnap push production oci://ghcr.io/me/shop

# A local or mounted directory in the same layout, to upload with any tool.
websnap push production file:///srv/out/shop

# Pull on a server, with the signature required.
websnap pull s3://releases/shop production --trusted-key release.pub
websnap pull https://cdn.example.com/shop/refs/production.snap.json --trusted-key release.pub
websnap restore production --output /srv/shop
```

S3 and Azure are tested in CI against the moto and Azurite emulators, not
the hosted services, and MinIO against a real MinIO server, which checks
every request's signature. R2 and other S3-compatible stores use the same
code but are not tested, and Google Cloud Storage and OCI registries are
experimental: tested only against stand-ins and the open-source
`registry:2`.

`websnap sync` keeps a release root at whatever a bucket reference names: it
fetches only missing objects, activates the snapshot atomically and removes
content that no kept release needs. With `--every`, it keeps following the
reference:

```sh
websnap sync s3://releases/shop production --root /srv/shop \
  --trusted-key release.pub --require-signature --every 30s
```

#### Release statements

A snapshot signature says what was built, not that it is the current release
of `production`: whoever can write the bucket could serve an older signed
snapshot again, keep serving a stale one, or copy one reference over another.
`push --sign` therefore writes a signed release statement into the reference
that binds the snapshot to the channel name, a sequence number that grows
with each publication, the issue time and, optionally, an expiry, platforms
and a minimum receiver version:

```sh
websnap push production s3://releases/shop --sign release.key \
  --expires 30d --platform linux-x86_64 --min-receiver 0.1.0
```

Receivers check the statement before fetching anything. They refuse a
statement for another channel, an expired one, one for another platform or
a newer receiver, and, once they have accepted a trusted statement for a
channel, any older one (a rollback) or a reference without one. The highest
accepted sequence per bucket and channel is kept in the store
(`state/releases.json`), or in `--state-dir` / `WEBSNAP_STATE_DIR` so that
deleting a cache does not forget it. `--max-age 7d` refuses a statement
issued more than a week ago, which bounds what a first-time receiver can be
given; publish at least that often. `--allow-downgrade` accepts an intended
downgrade; `--require-release` refuses references without a trusted
statement from the start, and update channels always require one. With
`--expires`, publish again before it runs out: the same snapshot gets the
next sequence number. The publisher also remembers the last number it wrote
to each reference, so reading a stale reference through a cache cannot make
it reuse one.

#### Thresholds and trust roots

`--sign` can be repeated, and `websnap cosign` adds signatures to a
reference's statement from other machines, so no single key can publish:

```sh
websnap push production s3://releases/shop --sign alice.key
websnap cosign s3://releases/shop production --key bob.key
websnap pull s3://releases/shop production \
  --trusted-key alice.pub --trusted-key bob.pub --trusted-key carol.pub --threshold 2
```

A trust root names the keys instead, and lets them change without touching
every receiver. It has a `root` role, whose keys sign root documents, and a
`release` role, whose keys sign releases, each with a threshold:

```sh
websnap root init -o root.json --expires 365d \
  --root-key r1.pub --root-key r2.pub --root-key r3.pub --root-threshold 2 \
  --release-key alice.pub --release-key bob.pub --release-key carol.pub --release-threshold 2
websnap root sign root.json --key r1.key --key r2.key
websnap root publish root.json s3://releases/shop
websnap sync s3://releases/shop production --root /srv/shop --trust-root root.json
```

Receivers pin `root.json` once. To rotate keys, or revoke a lost one, write
the next version and have a threshold of the current root keys and of the
new ones sign it:

```sh
websnap root rotate root.json -o root-2.json --release-key bob.pub --release-key carol.pub --release-key dave.pub
websnap root sign root-2.json --key r1.key --key r3.key
websnap root publish root-2.json s3://releases/shop
```

Receivers find `roots/2.root.json` in the bucket, check it against the root
they trust, and from then on trust only its keys; a bucket that later hides
it does not take them back. A root past its expiry is refused, so publish a
new version before then; this also limits how long withholding a new root
can keep a receiver on old keys. The format is in
[spec/snapshot.md §8.2](spec/snapshot.md#82-trust-roots).

This guards against rollback, freeze, channel substitution and a single
stolen key. It borrows root rotation and thresholds from The Update
Framework but is not TUF: there are no delegations and no separate snapshot
or timestamp roles.

#### Fetching from nearby machines

A machine that already holds a release can serve its store to others on the
same network, so a fleet fetches each object from the bucket once:

```sh
websnap share --root /srv/shop --listen 10.0.0.5:8417     # on a machine that synced
websnap sync s3://releases/shop production --root /srv/shop \
  --peer http://10.0.0.5:8417 --peer http://10.0.0.6:8417  # on the others
```

`share` serves content-addressed objects and manifests only, read-only;
references and descriptors always come from the bucket, after the usual
signature and release checks. Each object a peer returns is checked against
its identity before use, and a missing, wrong or unreachable peer falls
back to the next one and then to the bucket, so a peer can slow a receiver
down but not change what it installs. Peers on private, loopback and
link-local addresses may use plain `http://`; others need `https://`.
Bucket credentials are never sent to peers, and peers learn which objects
a receiver asks for. Peers are listed explicitly; there is no discovery.

A `share` server answers 64 connections at once and turns others away
with 503. A receiver turned away waits a moment and asks again, a few
times, before taking that object from the bucket, and leaves a busy peer
alone for a short pause that grows while it stays busy. A peer that cannot
be reached is skipped for the rest of the transfer.

Transfers make up to 16 requests at a time; `WEBSNAP_BUCKET_CONCURRENCY`
(1 to 64) changes that, for example under a provider's rate limit.

The bucket layout is specified in [spec/bucket.md](spec/bucket.md).
Objects are uploaded with `Cache-Control` set: content is immutable and
references are revalidated on every request, so a CDN in front of the bucket
needs no purge.

### Fleets (Mesh, experimental)

`websnap distribute` updates every machine of a fleet, running `websnap
sync` on each over SSH (Ctrl-C stops those too; a node that has not
activated the new release yet keeps its current one). With the mesh, a few seeds fetch from the source and the others
mostly from each other, while objects are still arriving:

```sh
websnap mesh ca --group web --dir ./web-ca                # once; keep it off the nodes
websnap mesh issue node-1 --ca ./web-ca --output ./creds/node-1   # per node, and one for this machine
websnap mesh serve --group web --name node-1 --listen 10.0.0.11:8418 \
  --credentials /etc/websnap/mesh --root /srv/shop          # on each node, under your service manager
websnap distribute production --fleet fleet.toml --credentials ./creds/deployer
```

```toml
[fleet]
name = "web"                     # the group

[distribution]
strategy = "balanced"            # fastest, lowest-origin, lowest-bandwidth
seeds = 2
root = "/srv/shop"
credentials = "/etc/websnap/mesh"

[origin]                         # this machine, serving the snapshot while it runs
name = "deployer"
address = "10.0.0.2:8419"

[[nodes]]
name = "node-1"
address = "10.0.0.11:8418"
ssh = "deploy@10.0.0.11"
region = "eu-west"
```

With `--origin s3://...` the snapshot is published to a bucket first and
seeds fetch from there instead. `--direct` turns the mesh off: every node
syncs from the source alone. The report gives bytes from the source, from
other nodes and across regions, per node and in total.

Nodes authenticate each other with mutual TLS (TLS 1.3, rustls) using
certificates from the group's CA; `mesh revoke` writes a revocation list
that nodes pick up from their credentials directory without a restart, and
connections opened before it are not reused. A revocation list is valid for
30 days by default and nodes refuse every peer once theirs has expired, so
renew it with `mesh crl` before then. A
node serves only snapshots admitted to the group (by `sync --mesh-group`,
`distribute` or `mesh admit`), and only their objects, so knowing an
object's hash is not enough to fetch it. Everything a node receives is
verified against the snapshot's identity, so a faulty or hostile node can
withhold content but not change it; one that sends bad data is dropped.
Nodes are listed in the fleet file; there is no discovery. `mesh serve`
runs in the foreground, and `distribute` starts nothing on the nodes.

Mesh has been tested with separate processes on one machine, not yet
measured across a real multi-machine network; see
[benchmarks/README.md](benchmarks/README.md#fleet-deploys) for the dry run
and a simulation of larger fleets.

### Netlify, Vercel and Cloudflare Pages (experimental)

`push` also publishes to static hosting platforms. WebSnap computes each
platform's own content digests from the verified snapshot, asks which files
the platform lacks, uploads only those and then creates the deployment, so
a release that changes three files uploads three files:

```sh
NETLIFY_AUTH_TOKEN=... websnap push web netlify://my-site.netlify.app
VERCEL_TOKEN=...       websnap push web vercel://my-team/web
CLOUDFLARE_API_TOKEN=... websnap push web cloudflare-pages://ACCOUNT_ID/web

websnap push web netlify://my-site.netlify.app --preview --branch feature-x
```

- Tokens are read from the environment only, never from arguments, and sent
  only to the platform's API over HTTPS.
- `push` waits until the deployment is live and reports its URL and how
  much was uploaded. `--preview` creates a Netlify draft, a Vercel preview
  or a Cloudflare Pages preview branch instead of a production deployment.
- Vercel receives the files through its Build Output API, so it serves them
  as they are and runs no build. On Cloudflare Pages, a top-level `_headers`
  and `_redirects` are sent with the deployment; Pages Functions
  (`_worker.js`, `_routes.json`) are refused and stay with Wrangler.
- Symbolic links are published as the files they point to.
- The SDKs expose this as `deploy` (Node.js, Python and Ruby) and
  `Client.Deploy` (Go), and the GitHub Action takes a hosting platform as its
  `destination`, with a `preview` input.

### Kubernetes

The Helm chart in [`charts/websnap`](charts/websnap) runs pods that serve a
release from a bucket. An init container fetches and verifies the release
before the server starts; a sidecar follows the reference and switches each
pod to new releases atomically, fetching only what changed, without a
restart or a new image:

```sh
kubectl create secret generic bucket-read --from-literal=AWS_ACCESS_KEY_ID=... \
  --from-literal=AWS_SECRET_ACCESS_KEY=...
helm install shop charts/websnap \
  --set source.location=s3://releases/shop --set source.ref=production \
  --set source.credentialsSecret=bucket-read \
  --set 'trust.keys[0]=ed25519:...'

# Publishing is the same as anywhere else; pods switch within 30 s.
websnap push production s3://releases/shop
```

Releases must be signed by a listed key unless `trust.requireSignature` is
set to false. The default server is nginx with the chart's configuration;
any other image can serve `/srv/app/current`. Servers that load their code
once, such as Node.js, should turn the sidecar off and roll out new pods
instead. See the [chart's README](charts/websnap/README.md).

### Ansible

The collection in [`ansible`](ansible) installs websnap from a
checksum-verified release (or a binary you provide, until the first release
is published) and deploys with it. `websnap_sync` brings hosts to
a bucket reference, `websnap_push` sends releases over SSH from the control
node, and `websnap_rollback` switches back instantly. All three are
idempotent and support check mode where it makes sense; the `follow` role
runs `websnap sync --every` as a hardened systemd service:

```yaml
- hosts: web
  become: true
  roles:
    - role: mgshuheb.websnap.install
    - role: mgshuheb.websnap.follow
      websnap_follow_source: s3://releases/shop
      websnap_follow_ref: production
      websnap_follow_root: /srv/shop
      websnap_follow_trusted_keys: ["ed25519:..."]
      websnap_follow_environment: "{{ vault_bucket_read_credentials }}"
```

`websnap sync --dry-run` reports whether a release root would change while
reading only the descriptor. See the [collection's README](ansible/README.md).

### Activation hooks

Most servers need something to happen around a switch: check a
configuration, reload a service, purge a cache. Those commands live in a
hooks file on the server, never in the snapshot, so pushing a release
can't run anything. Pass the file to the command that activates there:
`websnap serve` (in the deploy key's forced command), `websnap sync` or
`websnap rollback`.

```toml
# /etc/websnap/app.hooks.toml (root-owned, not group- or world-writable)

# Runs after the release is built, before the switch. Any failure leaves
# the current release active.
[[before_activate]]
command = ["/usr/sbin/nginx", "-t"]

# Runs after the switch, in order.
[[after_activate]]
command = ["/usr/bin/systemctl", "reload", "nginx"]
timeout = 30              # seconds; default 60, at most 3600
on_failure = "rollback"   # or "fail" (default) or "ignore"

# A health check: the new release must answer, or the previous one returns.
[[after_activate]]
command = ["/usr/bin/curl", "-fsS", "--retry", "5", "--retry-connrefused", "http://127.0.0.1:8080/healthz"]
on_failure = "rollback"

[[after_activate]]
command = ["/usr/bin/curl", "-fsS", "-X", "POST", "https://cdn.example.com/purge"]
on_failure = "ignore"
```

```sh
websnap sync s3://releases/shop production --root /srv/shop --hooks /etc/websnap/app.hooks.toml --every 30s
```

- Each `command` is an argument list run directly, without a shell, so
  nothing in it is expanded. Programs are found on `PATH` unless given as an
  absolute path.
- Hooks see `WEBSNAP_EVENT`, `WEBSNAP_ROOT`, `WEBSNAP_SNAPSHOT`,
  `WEBSNAP_PREVIOUS` (empty for the first release) and `WEBSNAP_RELEASE`,
  the release directory. They run one at a time, in the release root, while
  the root's activation lock is held. Their output goes to standard error.
- A hook that exits non-zero, can't start or runs past its timeout fails.
  Its whole process group is stopped on a timeout.
- `fail` keeps the new release active and fails the command. `rollback`
  switches back to the previous release, runs the after hooks again for it
  with `WEBSNAP_ROLLBACK_FROM` set, and fails the command. `ignore` prints a
  warning and goes on.
- A failed hook exits with status 9. A push reports it as an error of kind
  `hook`, which the SDKs raise as `HookError` (Python), `Websnap::HookError`
  (Ruby), `ErrHook` (Go) and `WEBSNAP_HOOK` (Node.js). They also take the hooks file as the `hooks`
  option of `sync` and `rollback`.
- Activating the release that is already current runs no hooks.
- `sync` quarantines a release whose hooks failed (`state/quarantine.json`
  in the release root): later runs, and every round of `--every`, skip it
  without fetching anything until the reference names another release, so a
  broken release is not activated and rolled back again and again. The
  error is reported once. `--retry-quarantined` tries it again.

The same file can name shared paths: what an application writes there
outlives its release.

```toml
shared_dirs = ["log", "tmp", "storage"]   # created under <root>/shared/ when missing
shared_files = ["config/master.key"]      # must exist under <root>/shared/
```

- Each release directory gets a relative symbolic link at each shared path
  to the same path under `<root>/shared/`, replacing whatever the snapshot
  has there. Links are made before the release is published and before the
  `before_activate` hooks run, so a migration already sees the shared
  database.
- A shared file that doesn't exist stops the activation, and the current
  release stays active. Paths are relative, without `.` or `..`, and none
  lies inside another; a parent directory must be in the snapshot.
- Re-verifying an existing release leaves shared paths out. Recycling a
  release directory removes its links without following them.
- Shared paths need symbolic links, so they are not available on Windows.

### Rails and Capistrano

The `websnap` gem (see [`ruby/`](ruby/README.md)) has a Rails preset and a
Capistrano plugin. Build as usual, with gems installed for deployment, then
pack or deploy:

```sh
bundle config set --local deployment true
bundle config set --local without "development test"
bundle install && RAILS_ENV=production bin/rails assets:precompile

websnap-rails pack . --name shop --push ssh://deploy@web1/srv/shop
websnap-rails hooks --restart "sudo systemctl restart shop" > shop.hooks.toml   # for the server
```

The preset packs the application with its vendored gems and precompiled
assets, and leaves out logs, `tmp/`, `storage/`, development databases,
`config/master.key` and `config/credentials/*.key`. It records the Rails,
Ruby and Bundler versions, the start command and the platform of native gems
in the descriptor (`websnap pack --runtime`). It reads the project's files
and never runs its code. With `--no-vendor`, gems stay out and the server's
hooks install them into a shared `vendor/bundle`. Gems vendored on the build
machine have to match the servers' platform and Ruby.

The hooks file shares `log`, `tmp`, `storage`, `public/system` and
`config/master.key`, runs `bin/rails db:migrate` in the new release before
the switch, and can restart the application and check a health URL after it,
switching back on failure.

With Capistrano, the plugin replaces `capistrano/deploy` and the git
plugin:

```ruby
# Capfile
require "capistrano/setup"
require "websnap/capistrano"
install_plugin Websnap::Capistrano

# config/deploy.rb
set :deploy_to, "/srv/shop"
set :websnap_build, [%w[bin/rails assets:precompile]]
set :websnap_restart, %w[sudo systemctl restart shop]
set :websnap_health_url, "http://127.0.0.1:3000/up"
```

`cap production deploy` builds and packs the application once on your
machine, sends each server only the objects it lacks, and switches every
server atomically in `deploy:publishing`, so tasks that work in
`current_path` keep working. `deploy:rollback` (and `ROLLBACK_RELEASE`) use
websnap's rollback. Servers need `websnap` installed, the shared files in
`<deploy_to>/shared/`, and SSH access from the deploying machine with the
system `ssh` client; the plugin writes `<deploy_to>/hooks.toml` from the
settings. CI deploys [`examples/rails`](examples/rails), a Rails 8.1
application, with `cap` over SSH, serves it with puma and checks shared data,
migrations, transfer sizes and both kinds of rollback (`e2e/rails.sh`).

On that application, over an emulated 20 ms, 100 Mbit/s link, a release
with a view and a migration changed sent 9 KiB and was live in 0.63 s;
rsync sent 172 KiB and took 0.75 s in place or 1.23 s into a new release
directory. A puma update sent 860 KiB. The method and every number are in
[benchmarks/README.md](benchmarks/README.md#rails-application).

### Desktop apps (Electron, Tauri)

An installed app can follow a signed channel for the content it loads: its
web UI, plugins or models. Each installation keeps a release root in its
data directory and downloads only the objects it lacks, so a release that
changes a few files costs a few files. Releases are verified, built beside
the running one and activated atomically for the next start. The app binary
itself is still updated by its normal updater.

Publish with a signing key, to a bucket or to a directory you upload to any
static host. The key signs both the snapshot and the reference's release
statement, which update channels require:

```sh
websnap pack dist --name stable --sign release.key
websnap push stable s3://updates/app --sign release.key   # or file:///srv/out/app, then upload
```

In Electron's main process, with `@websnap/electron`:

```js
const { app, net, protocol, BrowserWindow } = require('electron')
const path = require('node:path')
const { createUpdater, createAssetHandler } = require('@websnap/electron')

protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }])

const updater = createUpdater({
  source: 'https://updates.example.com/app/refs/stable.snap.json',
  root: path.join(app.getPath('userData'), 'content'),
  trustedKeys: ['ed25519:...'],
})

app.whenReady().then(async () => {
  // Chosen once per process: the shipped content until the first update.
  const dir = await updater.contentDir(path.join(__dirname, 'dist'))
  protocol.handle('app', createAssetHandler({ dir: () => dir, net }))
  new BrowserWindow().loadURL('app://ui/index.html')

  const { restartRequired } = await updater.update()
  if (restartRequired) {
    // Offer a restart, or let the next launch pick the release up.
  }
})
```

`update` activates at most one release per process and refuses unsigned
or foreign-signed releases; `check` reads only the signed descriptor, and
`rollback` returns to the previous release. Package the native module
outside the asar archive (`asarUnpack: ["**/*.node"]` in electron-builder).
`examples/desktop/electron` is a complete app; CI starts it repeatedly inside
Electron (`e2e/electron.sh`) against a bucket that receives signed releases
and checks what the window rendered after each start, a refused foreign-signed
release and a rollback.

In a Tauri app, or any Rust application, use `websnap_core::channel` (the
`http` feature, on by default):

```rust
use websnap_core::channel::{resolve_asset, Channel};
use websnap_core::sign::TrustPolicy;

let trust = TrustPolicy::from_specs(&["ed25519:...".into()], true)?;
let channel = Channel::open(
    "https://updates.example.com/app/refs/stable.snap.json",
    None,
    app_data_dir.join("content"),
    trust,
)?;
let dir = channel.current()?.map(|r| r.dir).unwrap_or(bundled_dir);
// In a custom protocol handler: never serves files outside `dir`.
let file = resolve_asset(&dir, request.uri().path());
// In the background; it applies from the next start.
std::thread::spawn(move || channel.update());
```

`examples/desktop/tauri` is a complete Tauri 2 app that serves its release
through an `app://` protocol; CI runs it under WebKitGTK (`e2e/tauri.sh`)
through the same sequence as the Electron app. Neither is tested as a
packaged installer build.

`resolve_asset` percent-decodes the path, maps `/` to `index.html` and
refuses `..`, backslashes, drive letters and anything that is not a regular
file inside the release. The same channel API serves Capacitor and other
shells that load a directory of web content.

## Performance

Measured on a 4-core Linux machine with a synthetic 1 GB web release
(24,782 files) and its one-edit successor, over SSH through an emulated
20 ms, 100 Mbit/s link. Medians of 3 runs, all from one run of the suite;
the method, the full results (including xdelta3, zsync and casync) and what
was not measured are in [benchmarks/README.md](benchmarks/README.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/readme/bench-dark.png">
  <img alt="Next release of a 1 GB web release after one edit. Bytes sent: websnap push --activate 64.5 KiB, rsync -az --delete 769.3 KiB, rsync with checksums 1158.4 KiB. Time: websnap push --activate 0.992 s, websnap push 0.691 s, rsync 1.306 s, rsync with checksums 1.754 s." src="site/readme/bench-light.png" width="880">
</picture>

| Scenario | websnap | rsync -az |
|---|---:|---:|
| Next release (one edit), sent bytes | 64.5 KiB | 769.3 KiB |
| Next release, verified and activated atomically | 0.99 s | 1.31 s (in place) |
| Next release, verified in store | 0.69 s | |
| Identical release, already active | 0.66 s, 8 KiB | 1.19 s, 563 KiB |
| Cold distribution of 1 GB, verified and activated | 49.9 s, 580 MiB | 48.7 s, 575 MiB |
| Pack 1 GB into an empty store (local) | 3.3 s | |
| Restore 1 GB, verified (local) | 1.59 s | 2.02 s (`rsync -a` copy) |

Activation recycles the oldest of the three release directories a release
root keeps, rewriting only files that differ after hashing every file. A
server's first activations, which have no older directory to recycle, write
the whole release (1.7 s for 1 GB here). Cold distribution is within
2.5% of rsync and 3.0% of `tar | zstd | ssh`. As an offline update file, a
`.snap.delta` for this change is 56.5 KiB; xdelta3's is smaller (5.0 KiB)
but needed 1.5 GiB of memory to produce, and zsync and casync moved
1.94 MiB and 1.03 MiB.

## Supported platforms

| Platform | CLI | Node.js SDK | Python (3.9+) | Go (1.22+) | Ruby (3.1+) | Atomic release activation |
|---|---|---|---|---|---|---|
| Linux x86-64, ARM64 (glibc) | yes | yes | yes | yes | yes | yes |
| macOS x86-64, ARM64 | yes | yes | yes | yes | yes | yes |
| Windows x86-64 | yes | yes | yes | yes | yes | yes, with pointer files |

Snapshots record regular files, directories, relative symbolic links within
the artifact and the executable bit. Ownership, timestamps, extended
attributes, ACLs, hard links and special files are not recorded. Restoring a
snapshot whose paths collide on a case-insensitive filesystem, or that needs
symbolic links where they are unavailable, fails instead of producing a
different tree.

## Documentation

- [Snapshot format](spec/snapshot.md) and [transfer protocol](spec/transfer.md)
- [Benchmark methodology and results](benchmarks/README.md)
- `websnap help <command>` for every CLI option
- [Changelog](CHANGELOG.md)
- The project website is static HTML in [`site/`](site/); the README images
  are rendered from `site/readme/visuals.html` by `node site/readme/render.mjs`

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Participation is governed by the
[code of conduct](CODE_OF_CONDUCT.md).

## Security

Report vulnerabilities privately as described in [SECURITY.md](SECURITY.md),
which also summarizes the threat model.

## License

Apache License 2.0. See [LICENSE](LICENSE).
