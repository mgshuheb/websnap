# WebSnap transfer protocol, version 1

Status: draft for v0.1. The protocol moves one snapshot from a *sender* to a
*receiver* over any reliable, ordered byte stream (an SSH channel, a pipe).
Authentication and encryption are the transport's responsibility.

## Frames

```
type    u8
length  u32 LE   payload length, at most the negotiated maximum
payload          canonical CBOR map (spec/snapshot.md §2)
```

| Type | Name     | Payload keys                                                    |
|------|----------|-----------------------------------------------------------------|
| 1    | Hello    | 0 version, 1 max frame bytes, 2 codec ids, 3 agent string, ? 4 feature names |
| 2    | Offer    | 0 descriptor JSON, 1 activate (bool), ? 2 reference name        |
| 3    | Request  | 0 snapshot reference (text)                                     |
| 4    | Status   | 0: 0 complete, 1 need manifest, 2 have manifest; 1 base manifests |
| 5    | Manifest | 0 codec, 1 raw length, 2 payload, ? 3 base manifest             |
| 6    | Want     | 0 concatenated 32-byte blob identities, 1 last (bool)           |
| 7    | Objects  | 0 array of [id, codec, raw length, payload]                     |
| 8    | Done     | (empty map)                                                     |
| 9    | Result   | 0 ok, 1 message, 2 activated, 3 previous (optional)             |
| 10   | Error    | 0 error kind, 1 message                                         |
| 11   | Packed   | 0 codec, 1 raw length, 2 payload (an encoded `Objects` payload) |

Unknown frame types, unknown keys and frames above the limit are protocol
errors. The default maximum frame is 32 MiB; each side uses the smaller of
its own and the peer's value (but at least 1 MiB).

## Session

Both sides send `Hello` immediately and read the peer's. Versions must be
equal; both sides must support raw and zstd.

`Hello` key 4 lists optional features the side accepts. Version 1 defines
one: `packed`, meaning the side accepts `Packed` frames. Unknown feature
names are ignored; a side lists at most 64.

The initiator then sends either `Offer` (it is the sender, as in `push`) or
`Request` (it wants the peer to send, as in `pull`, after which the peer
sends `Offer`).

An `Offer` may carry a reference name (same rules as store reference names).
The receiver validates it before the transfer and points the reference at the
snapshot only after the snapshot is complete and verified. A sender answering
a `Request` for a reference name offers that name.

```
sender                                  receiver
Offer(descriptor, activate) ───────────▶
                            ◀─────────── Status
[Manifest]                  ───────────▶  only if Status = need manifest
                            ◀─────────── Want … Want(last)
Objects … Objects           ───────────▶
Done                        ───────────▶
                            ◀─────────── Result
```

With *need manifest*, the receiver lists up to 16 manifest identities it
holds (the reference implementation offers those of its 8 most recently
used snapshots). The sender MAY send the manifest as a zstd frame that uses
the raw bytes of one of those manifests as a reference prefix (key 3 names
it; codec is zstd). The decoder window is bounded by the sum of base and
manifest size and both are limited to 64 MiB. Consecutive releases share
most entries, so this delta is typically a small fraction of the compressed
manifest. The decoded manifest is verified against the offered identity
either way.

If Status is *complete* (the receiver retains the snapshot and holds all its
blobs) the sender skips straight to waiting for `Result`; no manifest or
payload is sent. This is the zero-payload path for identical snapshots.

### Receiver obligations

- Parse the descriptor and apply its signature policy before anything else.
- Verify a received manifest against the offered manifest identity and the
  manifest against the snapshot identity.
- Request exactly the blobs the manifest references that it lacks. Which
  earlier snapshots supplied the rest is irrelevant: reuse is
  version-independent.
- Reject objects it did not request, duplicates, and objects whose declared
  length differs from the manifest. Decode within the declared length and
  verify every blob against its identity before storing it.
- Store verified blobs as they arrive (atomically), and record the transfer
  as in progress so garbage collection keeps them. An interrupted session
  therefore loses at most the batches in flight; the next session requests
  only what is still missing.
- Retain the snapshot only after every blob is present and synced, then send
  `Result`. If `activate` was requested, materialize and activate the release
  first; refuse activation when not configured for it. A receiver MAY build
  the release while objects arrive (the reference implementation writes each
  file once every object it needs is verified and stored), but activates it
  only after the snapshot is complete.
- With activation, `Result` carries `previous`: the release that was current
  before it, equal to the new snapshot when the destination already served
  it. It is absent when nothing was activated or no release was current.

### Sender obligations

- Send only blobs the snapshot references and the receiver requested.
- Send blobs in their stored encoding; senders MAY re-encode.
- Send `Packed` frames only to a peer that listed `packed`.

### Packed batches

A `Packed` frame carries the payload of an `Objects` frame (the canonical
CBOR map, without the frame header), compressed as a whole with the given
codec, so compression spans object boundaries. Small objects compress much
better together than one by one. The receiver rejects a raw length above the
negotiated maximum frame, decodes within it, and then treats the result
exactly as an `Objects` frame; every obligation above applies to the objects
inside. Senders usually put objects inside in raw encoding.

Packing costs CPU on both sides and pays off on slow links only. The
reference sender starts unpacked and switches to packed batches if, after
16 MiB, it has sent less than 40 MB/s; `Packing::Always` and
`Packing::Never` override this.

### Errors

Either side may send `Error` and close. Kinds: `not_found`, `integrity`,
`authentication`, `conflict`, `unsupported`, `limit`, `protocol`,
`transport`, `io`, `invalid_input`. A side that encounters a transport
failure simply stops; callers retry with backoff, and the retry resumes.

## SSH transport

`push` and `pull` run, through the system `ssh` client:

```
ssh -o BatchMode=yes -T -e none [-p PORT] [USER@]HOST websnap serve --root PATH
```

`BatchMode` disables interactive prompts, so unknown host keys and missing
credentials fail instead of hanging. The remote command words are restricted
to `[A-Za-z0-9._/~+=,@-]`, cannot start with `-`, and need no shell quoting.
The remote host needs a compatible `websnap` executable; nothing is
installed automatically. `WEBSNAP_SSH` replaces the client command (for
example to add `-i key`) and `WEBSNAP_REMOTE_COMMAND` names the remote
executable.

A release root contains `store/` (the content store), `releases/<hex>/`
(materialized snapshots), `current`, a symlink switched atomically with
rename on activation, and `previous`, a symlink to the release `current`
named before the most recent activation (absent until there is one).
`previous` is replaced, also atomically, before `current` is switched, so
that at every moment the two name the old and the new release; a web
server can serve files that pages from the replaced release still request.
Activating the release that is already current changes neither link.
On Windows, where creating symbolic links needs a privilege, `current` and
`previous` are regular files containing `releases/<hex>` and a newline,
written to a temporary name, flushed and renamed over the old file.

The reference implementation keeps the three most recently activated
release directories (`--keep-releases` on `serve` and `rollback`). Once that
many exist, activating a new release moves the least recently activated
directory that neither `current` nor `previous` names to a private staging
name, removes everything
the new manifest does not list, hashes every remaining file in full,
rewrites files that differ, have other hard links or are not regular files,
and renames the result into place. Symbolic links inside the old directory
are never followed. Retention never removes the directories `current` and
`previous` name; when one release directory is kept, `previous` is removed.
Activations of one release root are serialized by a lock on
`releases/.lock`.

## Static HTTP retrieval

A published `.snap` bundle can be pulled from any HTTP server supporting
single-range `GET` requests. The client reads the trailer and index
(two requests), computes missing blobs, and fetches their byte ranges,
merging ranges separated by at most 64 KiB into requests of at most 8 MiB,
with up to 8 requests in flight. Every object is verified as for the stream
protocol. HTTPS is required unless plain HTTP is explicitly permitted.
