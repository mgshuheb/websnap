# websnap for Go

```go
import "github.com/mgshuheb/websnap/go"
```

A Go package for [WebSnap](https://github.com/mgshuheb/websnap). It packages directories as
content-addressed snapshots, verifies and signs them, and distributes them to release roots over SSH
and to object storage. Each transfer moves only the content the destination lacks.

The package drives the `websnap` binary. It needs no cgo and no Rust toolchain, and cross-compiles
like any Go code. Install the binary from a release, the container image or `cargo install`, and keep
it on `PATH` (or set `Client.Binary`). The package needs Go 1.22 or later.

```sh
go get github.com/mgshuheb/websnap/go@main
```

## Publish and deploy

```go
ctx := context.Background()
var ws websnap.Client // websnap on PATH, the default store

snap, err := ws.Pack(ctx, "dist", &websnap.PackOptions{Name: "production", SigningKey: "release.key"})
// Publish to a bucket (credentials from the environment, or Client.Env)...
_, err = ws.Push(ctx, "production", "s3://releases/shop", nil)
// ...or straight to a server, switching to the release atomically.
_, err = ws.Push(ctx, "production", "ssh://deploy@web1/srv/shop", &websnap.PushOptions{Activate: true})
```

On a server, bring a release root to whatever the reference names. Only missing content is fetched,
every object is verified, and the switch is one atomic rename:

```go
trust := websnap.TrustOptions{TrustedKeys: []string{"ed25519:0f3a..."}, RequireSignature: true}
r, err := ws.Sync(ctx, "s3://releases/shop", "production", "/srv/shop", &websnap.SyncOptions{TrustOptions: trust})

// Or keep following it until ctx is cancelled:
err = ws.Follow(ctx, "s3://releases/shop", "production", "/srv/shop", 30*time.Second,
	&websnap.SyncOptions{TrustOptions: trust}, func(r *websnap.SyncResult) { log.Print("serving ", r.Snapshot) })

_, err = ws.Rollback(ctx, "/srv/shop", "", nil) // back to the previous release
```

## API

| Method | Does |
| --- | --- |
| `Pack`, `Inspect`, `Verify`, `Restore`, `Diff` | Create, describe, re-verify, reconstruct and compare snapshots |
| `Export`, `Import` | Portable `.snap` and incremental `.snap.delta` files |
| `Push`, `Pull` | Transfer to and from release roots (`ssh://` or directories), buckets and HTTPS |
| `Deploy` | Publish to Netlify, Vercel or Cloudflare Pages, uploading only missing files |
| `Sync`, `Follow` | Bring a release root to a bucket reference, once or continuously |
| `Rollback` | Activate the previous (or a named) release |
| `Distribute` | Update every node of a fleet file over SSH, through the mesh unless `Direct`; the report comes back also when nodes failed |
| `Current` | The active release of a release root and its directory, or nil |
| `Tag`, `Pin`, `Unpin`, `Remove`, `History`, `GC` | Manage the content store |
| `GenerateKey`, `PublicKey`, `Sign` | Ed25519 signing keys and signatures |

- **Errors.** Failures are `*websnap.Error` values with a stable `Kind`. Check them with
  `errors.Is(err, websnap.ErrIntegrity)`, `ErrAuthentication`, `ErrNotFound` and so on.
  `ErrHook` means a server-side activation hook failed; `SyncOptions.Hooks` and
  `RollbackOptions.Hooks` name the hooks file (see the project README). Transient
  network failures are retried before an error is returned.
- **Cancellation.** Cancelling the context interrupts the command, which stops at its next checkpoint
  and leaves stores, outputs and release roots as they were. The error then matches both
  `ErrCancelled` and `context.Canceled`. On Windows the process is ended instead.
- **Progress.** `Client.Progress` receives progress reports.
- **Retry warnings.** `Client.Log` receives retry warnings and other diagnostics.

## Security

- Commands run with argument lists, never through a shell. Values that start with `-` are passed after
  `--`, so they can't be read as options.
- Remote retrieval requires HTTPS. `AllowHTTP` exists for local test servers only.
- With `RequireSignature`, releases must carry an Ed25519 signature from one of `TrustedKeys`. The
  policy is checked before any content is fetched, and every object is verified against its BLAKE3
  identity.
- Nothing in a snapshot is executed.

Licensed under Apache-2.0.
