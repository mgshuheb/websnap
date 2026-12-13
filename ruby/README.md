# websnap for Ruby

```ruby
require "websnap"
```

A Ruby library for [WebSnap](https://github.com/mgshuheb/websnap). It packages directories as
content-addressed snapshots, verifies and signs them, and distributes them to release roots over SSH
and to object storage. Each transfer moves only the content the destination lacks.

The library drives the `websnap` binary. It is pure Ruby with no dependencies beyond the standard
library, and needs no compiler or Rust toolchain. Install the binary from a release, the container
image or `cargo install`, and keep it on `PATH` (or pass `binary:`). The library needs Ruby 3.1 or
later.

The gem is not on RubyGems yet. Bundler can install it from the repository:

```ruby
# Gemfile
gem "websnap", git: "https://github.com/mgshuheb/websnap", glob: "ruby/websnap.gemspec"
```

## Publish and deploy

```ruby
ws = Websnap::Client.new # websnap on PATH, the default store

snap = ws.pack("dist", name: "production", signing_key: "release.key")
# Publish to a bucket (credentials from the environment, or env:)...
ws.push("production", "s3://releases/shop")
# ...or straight to a server, switching to the release atomically.
ws.push("production", "ssh://deploy@web1/srv/shop", activate: true)
```

On a server, bring a release root to whatever the reference names. Only missing content is fetched,
every object is verified, and the switch is one atomic rename:

```ruby
trust = { trusted_keys: ["ed25519:0f3a..."], require_signature: true }
r = ws.sync("s3://releases/shop", "production", root: "/srv/shop", **trust)

# Or keep following it until the token is cancelled:
stop = Websnap::Cancellation.new
ws.follow("s3://releases/shop", "production", root: "/srv/shop", every: 30, cancel: stop, **trust) do |r|
  puts "serving #{r[:snapshot]}"
end

ws.rollback("/srv/shop") # back to the previous release
```

## API

| Method | Does |
| --- | --- |
| `pack`, `inspect_snapshot`, `verify`, `restore`, `diff` | Create, describe, re-verify, reconstruct and compare snapshots |
| `export`, `import` | Portable `.snap` and incremental `.snap.delta` files |
| `push`, `pull` | Transfer to and from release roots (`ssh://` or directories), buckets and HTTPS |
| `deploy` | Publish to Netlify, Vercel or Cloudflare Pages, uploading only missing files |
| `sync`, `follow` | Bring a release root to a bucket reference, once or continuously |
| `rollback` | Activate the previous (or a named) release |
| `current` | The active release of a release root and its directory, or `nil` |
| `tag`, `pin`, `unpin`, `remove`, `history`, `gc` | Manage the content store |
| `generate_key`, `public_key`, `sign` | Ed25519 signing keys and signatures |
| `version` | The binary's version |

Results are the command's JSON output as Hashes with symbol keys, such as `snap[:snapshot]` or
`r[:fetched][:payload_bytes]`. Options are keyword arguments; an unknown one raises `ArgumentError`.
Paths may be Strings or Pathnames. Durations (`expires:`, `max_age:`, `every:`, `timeout:`) are
seconds.

`verify`, `restore`, `import`, `pull`, `sync` and `follow` take the trust options: `trusted_keys:`,
`require_signature:`, `require_release:`, `allow_downgrade:`, `trust_root:`, `threshold:`,
`max_age:` and `state_dir:`.

- **Errors.** Failures raise a subclass of `Websnap::Error` with a stable `#kind`, an `#exit_code`
  and `#transient?`: `IntegrityError`, `AuthenticationError`, `NotFoundError`, `ConflictError` and
  so on. `HookError` means a server-side activation hook failed; `hooks:` on `sync` and `rollback`
  names the hooks file (see the project README). Transient network failures are retried before an
  error is raised. A binary that can't be started raises `Websnap::LaunchError`.
- **Cancellation.** Every method takes `cancel:`, a `Websnap::Cancellation`, and `timeout:`.
  Cancelling from another thread, or running out of time, interrupts the command, which stops at its
  next checkpoint and leaves stores, outputs and release roots as they were. The call then raises
  `CancelledError`. On Windows the process is ended instead.
- **Progress.** `progress:` receives progress reports (`{phase:, done:, total:}`).
- **Retry warnings.** `log:` receives retry warnings and other diagnostics.
- **Threads.** A client may be shared between threads while its settings are not changed. The
  `progress:` and `log:` callbacks run on a separate thread.

## Security

- Commands run with argument lists, never through a shell. Values that start with `-` are passed after
  `--`, so they can't be read as options.
- Remote retrieval requires HTTPS. `allow_http:` exists for local test servers only.
- With `require_signature:`, releases must carry an Ed25519 signature from one of `trusted_keys:`.
  The policy is checked before any content is fetched, and every object is verified against its
  BLAKE3 identity.
- Nothing in a snapshot is executed.

## Tests

```sh
cargo build --release -p websnap-cli
cd ruby && rake
```

The tests use `WEBSNAP_BIN`, the repository's release build or `websnap` on `PATH`. The bucket test
also needs an S3-compatible endpoint in `WEBSNAP_TEST_S3_ENDPOINT` with a bucket named `releases`.

Licensed under Apache-2.0.
