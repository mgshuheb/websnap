# WebSnap bucket layout, version 1

Status: draft for v0.1. A *bucket* is any key-value object store that can
serve keys over HTTPS: S3 and S3-compatible stores (Cloudflare R2, Google
Cloud Storage through its XML API, MinIO), Azure Blob Storage, or a static
directory behind a web server or CDN. The reference implementation also
writes the same layout to a local directory named `file:///absolute/path`,
for upload with other tools. A bucket holds snapshots as
individually addressed objects, so a publisher uploads only objects the
bucket lacks and a reader downloads only objects it lacks. No WebSnap server
runs next to the bucket.

## Keys

All keys are relative to a *prefix* chosen by the publisher (it may be
empty). `<hex>` is the 64-digit lowercase hexadecimal form of an identity.

| Key | Content | Mutable |
|-----|---------|---------|
| `objects/<hex[0..2]>/<hex>` | a blob (see Object encoding) | no |
| `manifests/<hex>` | a manifest (see Object encoding) | no |
| `snapshots/<hex>.snap.json` | the snapshot's descriptor (`spec/snapshot.md`), with signatures | no¹ |
| `refs/<name>.snap.json` | descriptor of the snapshot the reference names | yes |
| `roots/<version>.root.json` | a trust root (`spec/snapshot.md` §8.2) | no² |

¹ A publisher may rewrite it to add signatures; its snapshot never changes.
² Likewise, only to add signatures; a different root of the same version is
never written.

Reference names follow the store's rules: 1–128 characters of `[A-Za-z0-9._-]`,
not starting with `.`.

## Object encoding

An object's bytes are either a single zstd frame that declares its content
size, or the raw content. Readers tell them apart by the zstd magic number
`28 B5 2F FD` at the start. A writer must therefore zstd-encode any content
that itself starts with those four bytes. Readers decode with the content
size bounded by the manifest (for blobs) or the manifest size limit (for
manifests), and verify the identity of the decoded bytes before storing them.
An object that fails verification is an error, never retried as the other
encoding.

## Publishing

A publisher uploads, in this order:

1. every blob of the snapshot that the bucket lacks,
2. the manifest,
3. `snapshots/<hex>.snap.json`,
4. `refs/<name>.snap.json`, when a reference is published, with a release
   statement whose sequence follows both the one it replaces and the last
   one this publisher wrote to that reference.

Co-signers of a release read the reference, verify the statement's
signatures, add theirs and write it back. Buckets have no compare-and-swap:
a publish racing a co-signature loses one of the writes, and co-signing is
repeated. A trust root is uploaded under `roots/` before the first release
that only its keys sign.

Each step starts only after the previous one completed, so a reader that
finds a descriptor finds everything it refers to. Uploads are idempotent:
an interrupted publish is resumed by publishing again.

To decide which blobs the bucket lacks without listing it, a publisher may
assume that every blob of a snapshot whose `snapshots/` descriptor exists is
present, and so are the blobs of the snapshot the published reference
currently names. Other blobs are uploaded.

Immutable keys are sent with `Cache-Control: public, max-age=31536000,
immutable`; references with `Cache-Control: no-cache`.

## Reading

A reader starts from a descriptor: a reference (`refs/<name>.snap.json`) or a
snapshot (`snapshots/<hex>.snap.json`). It applies its trust policy to the
descriptor first (for a reference, including its release statement, see
[snapshot.md §8.1](snapshot.md)), then fetches the manifest unless it has it, checks that the
manifest describes the descriptor's snapshot, and fetches the blobs it lacks.

Over plain HTTPS the bucket's base URL is the descriptor URL without its
`refs/…` or `snapshots/…` suffix, so a bucket served by any web server can be
read with only the descriptor's URL.

## OCI registries

In an OCI registry repository, each key is an OCI image manifest whose
single layer holds the key's bytes (media type
`application/vnd.websnap.object.v1`, empty config), tagged by key:
`objects/<xx>/<hex>` as `o-<hex>`, `manifests/<hex>` as `m-<hex>`,
`snapshots/<hex>.snap.json` as `s-<hex>`, `refs/<name>.snap.json` as
`r-<name>` (names of at most 126 characters) and `roots/<n>.root.json` as
`root-<n>`. Readers check each layer against its SHA-256 digest and size.
A missing tag is a missing key.

## Peers

A receiver that holds a snapshot may serve the content-addressed keys of
its store, `objects/…` and `manifests/…`, over HTTP, encoded as above, to
other receivers. It MUST NOT serve `refs/`, `snapshots/` or `roots/` keys.
A receiver reading through peers reads every other key from the bucket,
checks each object a peer returns against the identity in its key, and
falls back to the next peer, then the bucket, on a miss, an error or a
mismatch. Peer credentials are never the bucket's.

## Deletion

Version 1 defines no garbage collection for buckets. Objects are never
rewritten, so a bucket can be pruned with the store's own lifecycle rules
(for example by age) only if references to old snapshots are pruned with
them.
