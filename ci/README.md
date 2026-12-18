# WebSnap in any CI system

Every recipe here runs the same thing: the WebSnap container image and its
`websnap-ci` helper, configured through environment variables. Pick your CI
system, copy the recipe, and replace the host, path and build commands.

| CI system | Recipe |
| --- | --- |
| GitHub Actions | the [`action/`](../action) in this repository |
| GitLab CI | [`gitlab/websnap.gitlab-ci.yml`](gitlab/websnap.gitlab-ci.yml) (include and extend) |
| Bitbucket Pipelines | [`bitbucket-pipelines.yml`](bitbucket-pipelines.yml) |
| CircleCI | [`circleci/config.yml`](circleci/config.yml) |
| Jenkins | [`Jenkinsfile`](Jenkinsfile) |
| Azure Pipelines | [`azure-pipelines.yml`](azure-pipelines.yml) |
| Buildkite | [`buildkite/pipeline.yml`](buildkite/pipeline.yml) |
| Anything else | run `websnap-ci` in the image, or install websnap and run [`websnap-ci`](websnap-ci) directly |

> **No release has been published yet.** The recipes pin
> `ghcr.io/mgshuheb/websnap:0.1.0`, which exists from the first release; until
> then, build the image from this repository's `Dockerfile` and use that tag.

## The image

`ghcr.io/mgshuheb/websnap:<version>` (linux/amd64 and linux/arm64) contains
`websnap`, `websnap-ci`, an SSH client and CA certificates. It has no
entrypoint, so CI systems can run shell steps in it. Images are published with
each release; to build one yourself:

```sh
docker build -t websnap .
docker run --rm -v "$PWD:/work" -w /work websnap websnap pack dist
```

The image works under any uid, as CI agents often run containers as their
own user.

## Configuration

| Variable | Meaning |
| --- | --- |
| `WEBSNAP_PATH` | Build output to snapshot (required) |
| `WEBSNAP_NAME` | Reference name, e.g. the branch |
| `WEBSNAP_STORE` | Content store directory. Cache it between runs |
| `WEBSNAP_SIGNING_KEY` | Ed25519 signing key: the key line or a file path |
| `WEBSNAP_DESTINATION` | Release root (a directory or `ssh://user@host/path`) or bucket (`s3://`, `gs://`, `azure://`, with the store's usual `AWS_*` or `AZURE_STORAGE_SAS_TOKEN` variables) |
| `WEBSNAP_ACTIVATE` | `true` to switch a release root to the new release atomically (not for buckets) |
| `WEBSNAP_SSH_PRIVATE_KEY` | Deploy key: key text or a file path |
| `WEBSNAP_SSH_KNOWN_HOSTS` | known_hosts line(s) for the server: text or a file path |
| `WEBSNAP_OUTPUT` | Also write a portable `.snap` bundle |
| `WEBSNAP_DESCRIPTOR` | Also write the `.snap.json` descriptor |
| `WEBSNAP_DOTENV` | Write `WEBSNAP_SNAPSHOT=<id>` to this file for later jobs |

Secrets are written to private temporary files, removed from the
environment before websnap runs, and deleted afterwards. Host keys are
always checked; get the line once with `ssh-keyscan -t ed25519 host` from a
trusted network and store it as `WEBSNAP_SSH_KNOWN_HOSTS`.

## Caching the store

The store holds the content of earlier releases. With it cached, packing
reuses unchanged content and the push negotiates against what the server
already has. Without it, each run still sends only what the server lacks,
since the receiver asks for missing objects; the cache makes packing faster.
Each recipe shows its CI system's cache mechanism.

## Preparing the server

Install websnap on the server, create a deploy user that owns the release
root, and pin the signature policy in that user's `authorized_keys`, so the
deploy key can only deliver signed releases to one place:

```
command="websnap serve --root /srv/app --trusted-key /etc/websnap/release.pub --require-signature",restrict ssh-ed25519 AAAA... ci-deploy
```

Generate the signing key once with `websnap key generate -o release.key`,
store it as a CI secret, and put the public key from
`websnap key public release.key` in `/etc/websnap/release.pub`. Point the
web server at `/srv/app/current`. See [SECURITY.md](../SECURITY.md).

## Testing

[`e2e/container.sh`](../e2e/container.sh) builds a server container with that
forced command and checks that an unsigned release is refused, that a signed
release activates, that a one-file change sends only that change, and that
secrets stay out of websnap's environment. CI runs it on every change.
