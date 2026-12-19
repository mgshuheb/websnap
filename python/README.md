# websnap for Python

Python bindings for [WebSnap](https://github.com/mgshuheb/websnap). It packages a directory as a
content-addressed snapshot, verifies and signs it, and distributes it to servers and object storage.
Each transfer moves only the content the destination lacks.

The bindings run the same Rust engine as the `websnap` CLI in-process, so no binary needs installing.
Operations release the GIL, and Ctrl-C cancels them cleanly.

```sh
pip install "websnap @ git+https://github.com/mgshuheb/websnap.git#subdirectory=python"
```

Building from source needs a Rust toolchain (1.89 or later). Requires Python 3.9 or later.

## Publish and deploy

```python
import websnap

# Snapshot the build output, sign it and name it.
r = websnap.pack("dist", name="production", signing_key="release.key")
print(r["snapshot"], r["new_blobs"], "new objects")

# Publish to object storage (credentials from AWS_* in the environment)...
websnap.push("production", "s3://releases/shop")

# ...or straight to a server's release root, switching to it atomically.
websnap.push("production", "ssh://deploy@web1/srv/shop", activate=True)
```

On a server, bring a release root to whatever the reference names. Only missing content is fetched,
every object is verified, and the switch is one atomic rename:

```python
r = websnap.sync(
    "s3://releases/shop", "production", "/srv/shop",
    trusted_keys=["ed25519:0f3a..."], require_signature=True,
)
if r["changed"]:
    print("now serving", r["snapshot"], "fetched", r["fetched"]["payload_bytes"], "bytes")

websnap.rollback("/srv/shop")  # back to the previous release, instantly
```

Point the web server at `/srv/shop/current`.

## API

| Function | Does |
| --- | --- |
| `pack(dir, *, name, exclude, include, signing_key, runtime, output, descriptor)` | Snapshot a directory |
| `inspect(snapshot)`, `verify(snapshot, *, trusted_keys, require_signature)` | Describe or re-verify a retained snapshot |
| `restore(snapshot, output, *, replace)` | Reconstruct a snapshot into a directory, atomically |
| `diff(old, new)` | Compare two snapshots |
| `export_bundle(snapshot, output, *, bases)`, `import_bundle(file)` | Portable `.snap` and `.snap.delta` files |
| `push(snapshot, destination, *, activate, name)` | Send to a release root (`ssh://` or a directory) or a bucket |
| `deploy(snapshot, destination, *, preview, branch)` | Publish to Netlify, Vercel or Cloudflare Pages, uploading only missing files |
| `pull(source, snapshot=None)` | Fetch from a bucket, a descriptor or bundle URL, or a release root |
| `sync(source, snapshot, root, *, keep_releases, dry_run, hooks)` | Bring a release root to a bucket reference |
| `rollback(root, snapshot=None, *, hooks)` | Activate the previous (or a named) release |
| `distribute(snapshot, fleet, *, origin, credentials, direct, parallel)` | Update every node of a fleet file over SSH, through the mesh unless `direct`; the report comes back also when nodes failed |
| `current(root)` | The active release, its directory and the previous one, or `None` |
| `tag`, `history`, `gc` | Manage the content store |
| `generate_key(output)`, `public_key(key)` | Ed25519 signing keys |

Every function returns a plain `dict`; the shapes are `TypedDict`s in `websnap._types`, re-exported
from `websnap`. Every function also accepts `store=` (default: `$WEBSNAP_STORE`, then the per-user
cache directory). Long operations accept:

- `progress=callback`, called as `callback(phase, done, total)` at most every 100 ms;
- `cancel=websnap.CancelToken()`, so another thread can call `token.cancel()`.

To run operations from asyncio, use `await asyncio.to_thread(websnap.sync, ...)`.

Errors are `websnap.WebSnapError` subclasses with a stable `kind`: `IntegrityError`,
`AuthenticationError`, `NotFoundError`, `TransportError`, `CancelledError` and so on. `HookError`
means a server-side activation hook named by `hooks=` failed (see the project README).
`InvalidInputError` is also a `ValueError`, and `NotFoundError` is also a `LookupError`. Transient
network failures are retried before an error is raised.

## Security

- Remote retrieval requires HTTPS. `allow_http=True` exists for local test servers only.
- Content is verified against its BLAKE3 identity before use. With `require_signature=True`,
  releases must carry an Ed25519 signature from one of `trusted_keys`. The policy is checked before
  any content is fetched.
- Bucket credentials are read from the environment, never from arguments, and never appear in
  results or errors.
- Nothing in a snapshot is executed.

Licensed under Apache-2.0.
