# websnap Helm chart

Serves a WebSnap release on Kubernetes. Releases are published to object
storage with `websnap push`; every pod fetches only the content it lacks,
verifies it and switches to it atomically.

Each pod has three containers sharing one volume, the release root:

| Container | Role |
| --- | --- |
| `websnap-init` | Fetches, verifies and activates the current release before the server starts, so a pod never serves a partial or unverified release. |
| `app` | Serves `<mountPath>/current`, mounted read-only. nginx by default. |
| `websnap-follow` | Checks the reference every `follow.interval` and switches to each new release with an atomic rename. Optional. |

## Install

Publish a signed release first:

```sh
websnap key generate -o release.key
websnap pack dist --name production --sign release.key
websnap push production s3://releases/shop
```

Then install the chart with read-only bucket credentials in a Secret and the
public key releases are signed with:

```sh
kubectl create secret generic bucket-read \
  --from-literal=AWS_ACCESS_KEY_ID=... --from-literal=AWS_SECRET_ACCESS_KEY=...
helm install shop charts/websnap \
  --set source.location=s3://releases/shop \
  --set source.ref=production \
  --set source.credentialsSecret=bucket-read \
  --set "trust.keys[0]=$(websnap --json key public release.key | grep -o 'ed25519:[0-9a-f]*')"
```

Publishing the next release is a `websnap push`; pods pick it up within
`follow.interval` without restarting.

The chart's default websnap image is `ghcr.io/mgshuheb/websnap` at the
chart's `appVersion`. Until that image is published, build it from the
repository's `Dockerfile` and set `websnap.image.repository` and
`websnap.image.tag`.

## Sources

| `source.location` | Credentials (keys of `source.credentialsSecret`) |
| --- | --- |
| `s3://bucket/prefix` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optionally `AWS_SESSION_TOKEN`; set `AWS_REGION`, or `AWS_ENDPOINT_URL` for R2 and MinIO, in `source.env` |
| `gs://bucket/prefix` | HMAC keys in the same `AWS_*` variables, or an OAuth access token in `GOOGLE_OAUTH_ACCESS_TOKEN` |
| `azure://account/container/prefix` | `AZURE_STORAGE_SAS_TOKEN` with read and list permission |
| `https://host/prefix/refs/NAME.snap.json` | none: any web server or CDN in front of the bucket |

For bucket locations, `source.ref` is the reference to follow, or a snapshot
identity (`b3:...`) to pin one release.

## Servers that load their code once

nginx resolves `current` on every request, so static sites switch in place.
A Node.js server, for example, has already loaded its code; turn the sidecar
off and roll out new pods for each release instead:

```sh
helm upgrade shop charts/websnap --reuse-values \
  --set follow.enabled=false --set app.nginx=false \
  --set app.image.repository=node --set app.image.tag=24-slim \
  --set 'app.command={node,/srv/app/current/server.js}' \
  --set app.readinessProbe.httpGet.path=/healthz
kubectl rollout restart deployment/shop-websnap   # after each push
```

Native dependencies in the release must match the node's platform.

## Values

| Value | Default | Meaning |
| --- | --- | --- |
| `source.location` | (required) | Where releases are published |
| `source.ref` | `production` | Reference or snapshot identity to serve |
| `source.credentialsSecret` | | Secret whose keys become environment variables of the websnap containers |
| `source.env` | `{}` | Non-secret settings such as `AWS_REGION` |
| `source.allowHttp` | `false` | Allow a plain `http://` endpoint (local development) |
| `trust.keys` | `[]` | Public keys (`ed25519:<hex>`) releases may be signed with |
| `trust.requireSignature` | `true` | Refuse releases not signed by a listed key |
| `follow.enabled` | `true` | Run the sidecar that switches pods to new releases |
| `follow.interval` | `30s` | How often the sidecar checks the reference (`s`, `m` or `h`) |
| `keepReleases` | `3` | Release directories kept per pod for rollback |
| `app.nginx` | `true` | Serve with the chart's nginx configuration |
| `app.image`, `app.command`, `app.args`, `app.port` | nginx-unprivileged, 8080 | The serving container |
| `mountPath` | `/srv/app` | Where the release root is mounted |
| `releaseVolume` | `emptyDir` (2 GiB) | Volume holding releases and the content store |
| `replicaCount` | `2` | Pods |

`values.yaml` documents the rest: images, resources, probes, scheduling and
security contexts.

## Security

- Releases must be signed by a key in `trust.keys`; the chart refuses to
  render without one unless `trust.requireSignature=false`.
- A refused or failed update leaves the current release serving; the sidecar
  logs the error and tries again at the next interval.
- Pods run as non-root users with read-only root filesystems, no Linux
  capabilities, the `RuntimeDefault` seccomp profile and no service account
  token. The app container mounts the release read-only.
- Bucket credentials need read access only.
