# WebSnap snapshot format, version 1

Status: draft for v0.1. This document specifies everything needed to produce
and consume WebSnap snapshots independently of the reference implementation.
The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 1. Model

A *snapshot* is an immutable directory tree. It is described by a *manifest*,
which lists every entry, and is stored as content-addressed *blobs*.

| Object        | Identity                                         | Covers                                   |
|---------------|--------------------------------------------------|------------------------------------------|
| Blob          | `H("websnap v1 blob", bytes)`                    | raw bytes of a file or chunk             |
| Manifest      | `H("websnap v1 manifest", manifest_cbor)`        | tree plus chunk layout and profile       |
| Snapshot      | `H("websnap v1 snapshot", tree_cbor)`            | logical tree only                        |
| Pack index    | `H("websnap v1 pack index", index_cbor)`         | bundle index checksum                    |

`H(context, data)` is BLAKE3 in derive-key mode with the given context string
and `data` as key material, producing 32 bytes. Identities are written as
`b3:` followed by 64 lowercase hexadecimal digits.

Identities never depend on physical encodings: compression, bundle layout,
transfer encoding and signatures do not change any identity.

### Logical identity and chunking profiles

The snapshot identity covers paths, entry types, executable flags, file
sizes, file content identities and symlink targets. It does **not** cover the
chunking profile or chunk lists. Two manifests of the same tree produced with
different chunking profiles therefore have different manifest identities and
the **same** snapshot identity. A snapshot identity names *what* the artifact
is; a manifest identity names one physical layout of it.

File content identity is the blob identity of the complete file contents,
regardless of how the file is chunked. A file stored as a single blob has a
blob identity equal to its content identity, so whole-file and chunk-level
deduplication share one namespace.

## 2. Canonical CBOR

All binary metadata uses a deterministic subset of CBOR (RFC 8949 §4.2.1):

- Only unsigned integers (major 0), byte strings (2), text strings (3),
  arrays (4), maps (5) and the simple values `false`/`true` are allowed.
- Lengths and integers MUST use the shortest encoding. Indefinite lengths
  are not allowed.
- Map keys MUST be unsigned integers in strictly ascending order.
- A decoder MUST reject any other input, unknown map keys, trailing bytes
  and nesting deeper than 16 levels.

Because every accepted document has exactly one encoding, identities computed
by independent implementations agree.

## 3. Manifest

```
manifest = {
  0: 1,               ; format version
  1: profile,         ; chunking profile id (uint)
  2: [* entry],       ; sorted by path, byte-wise
}
entry = {
  0: path,            ; bstr, see §4
  1: type,            ; 0 directory, 1 file, 2 symlink
  ? 2: true,          ; executable (files only; omitted when false)
  ? 3: size,          ; files: length in bytes
  ? 4: content,       ; files: 32-byte blob identity of the whole file
  ? 5: target,        ; symlinks: bstr
  ? 6: [* chunk],     ; files with 2 or more chunks
}
chunk = [id: bstr(32), length: uint]
```

The *tree encoding* used for the snapshot identity is the same document
without key 1 and without key 6 in any entry.

Validation rules (a reader MUST reject manifests that break any of them):

1. Entries are strictly ascending by path bytes (no duplicates).
2. Every entry whose path contains `/` has a parent path that is a
   directory entry of the same manifest. The root itself is implicit.
3. A file without key 6 is a single blob of `size` bytes whose identity is
   `content`, and `size` MUST NOT exceed the profile's maximum chunk size.
4. A file with key 6 lists at least two chunks, each of length 1 to the
   profile's maximum chunk size, whose lengths sum to `size`.
5. Symlink targets are non-empty, at most 4096 bytes, contain no NUL, are
   not absolute (`/`, `\` or drive letters) and, resolved lexically from the
   link's directory, never leave the snapshot root. Every component a
   target walks through, that is all but its last and other than `..`,
   names a directory entry of the manifest, compared byte for byte;
   otherwise `d -> .` and `e -> d/d/../../x` would each stay inside
   lexically while `e` resolves outside on disk. Requiring a directory
   rather than excluding symlinks keeps the rule sound on filesystems that
   fold case or normalize Unicode, where `L` can name the symlink `l`.
6. Readers enforce limits on entry count, manifest size, path length
   (default 4096 bytes), depth (default 256), file size and total size.

Readers verify content during reconstruction: every blob against its
identity and every multi-chunk file against its `content` identity.

## 4. Paths and filesystem semantics

Paths are relative byte strings with `/` separators. Components MUST NOT be
empty, `.` or `..`, MUST NOT contain NUL and are at most 255 bytes.

| Feature                    | Version 1 behaviour                                             |
|----------------------------|-----------------------------------------------------------------|
| Regular and empty files    | Preserved, including content and size.                          |
| Directories, empty dirs    | Preserved as explicit entries.                                  |
| Executable permission      | One bit. Restored as mode 0755, otherwise 0644; dirs 0755.      |
| Other permission bits, owner, ACLs, xattrs | Not preserved.                                  |
| Timestamps                 | Not preserved; packing is independent of them.                  |
| Symbolic links             | Preserved when relative and contained (rule 5). Other links are rejected when packing. |
| Hard links                 | Not preserved. Each path is packed and restored as an independent file; content is stored once. |
| Unicode names              | Stored as the bytes the filesystem reports; no normalization.   |
| Non-UTF-8 names (Unix)     | Preserved as bytes. Rejected when restoring on Windows.         |
| Sockets, FIFOs, devices    | Rejected when packing.                                          |
| Case/normalization collisions | Detected when restoring: an entry that maps to an existing name fails the restore. |
| Windows                    | Names reserved by Windows or containing `<>:"\|?*` are rejected when restoring there. |

Restorers MUST create entries in a fresh staging directory, MUST NOT follow
symlinks when creating entries (rule 2 guarantees no entry is beneath a
symlink), and MUST verify all content before publishing.

## 5. Chunking profile 1

Files of at most 65 536 bytes are a single blob. Larger files are split with
FastCDC 2020 (Xia et al., 2020) as implemented by the `fastcdc` crate's
`v2020` module: gear table seed 0, normalization level 1, minimum 16 384,
average 65 536 and maximum 262 144 bytes. If this yields one chunk the file
is a single blob. Changing any parameter requires a new profile id.

## 6. Reference descriptor (`.snap.json`)

A UTF-8 JSON object, written by the reference implementation with two-space
indentation and fields in this order:

```json
{
  "format": "websnap-snapshot/1",
  "snapshot": "b3:…",
  "manifest": "b3:…",
  "size": 284000000,
  "files": 1840,
  "requires": ["symlinks"],
  "runtime": {"node": ">=20"},
  "signatures": [{"key": "ed25519:…", "sig": "…"}],
  "release": {
    "channel": "stable",
    "sequence": 7,
    "issued": 1765584000,
    "expires": 1768176000,
    "platforms": ["linux-x86_64"],
    "min_receiver": "0.1.0",
    "signatures": [{"key": "ed25519:…", "sig": "…"}]
  }
}
```

`requires`, `runtime`, `signatures` and `release` are omitted when empty;
`release` is written only into references (§8.1). `requires`
lists capabilities a reader MUST implement (`symlinks`, `executables`); a
reader MUST reject unknown capabilities. Unknown other fields are ignored.
`runtime` is informational and is never executed. A descriptor does not
contain application bytes; the manifest and blobs must be available from a
store or bundle.

## 7. Bundles (`.snap`, `.snap.delta`)

```
offset 0   magic    89 57 53 4E 50 0D 0A 1A
offset 8   version  u32 LE = 1
offset 12  flags    u32 LE; bit 0 = complete (portable); other bits MUST be 0
offset 16  payloads object payloads, back to back
           index    canonical CBOR (below)
end - 56   trailer  u64 LE index offset, u64 LE index length,
                    32-byte pack-index identity of the index bytes,
                    8 bytes "WSNPEND\0"
```

```
index = {
  0: tstr,            ; descriptor JSON (§6)
  1: bool,            ; complete
  2: [* bstr(32)],    ; base snapshots omitted from an incremental bundle
  3: [* object],      ; sorted by (kind, id), unique
  ? 4: bstr(32),      ; incremental only: manifest delta base
}
object = [kind, id: bstr(32), codec, offset, length, raw_length]
kind   = 0 blob / 1 manifest
codec  = 0 raw / 1 zstd frame / 2 LZ4 block
```

A portable bundle contains the manifest and every blob it references. An
incremental bundle omits blobs referenced by its base snapshots; it applies
to any store holding that content, however it was obtained. Readers MUST
check the magic, version, flags, trailer, index checksum, that every object
lies between offset 16 and the index, that no two objects overlap, that
sizes respect limits before allocating, and MUST verify every object against
its identity. Readers MAY skip objects the manifest does not reference.

When key 4 is present, the manifest object is not the manifest itself but
a zstd frame that decodes to it using the manifest with that identity as a
raw prefix (zstd `--patch-from`); a reader needs that manifest and MUST
verify the decoded manifest against its identity. Writers use it when it is
smaller than compressing the manifest alone. Portable bundles MUST NOT have
key 4.

The index is at the end so a bundle can be written in one pass and read
selectively, for example with HTTP range requests.

## 8. Signatures

A signature is Ed25519 (RFC 8032, verified strictly) over
`"websnap-signature-v1" || 0x00 || snapshot_id` where `snapshot_id` is the
32 raw identity bytes. Keys are written `ed25519:<64 hex>`; signatures as
128 hex digits. Because the snapshot identity commits to the entire logical
tree, a valid signature authenticates every path, mode, link and byte.

Verifiers distinguish: structurally valid; hash-verified (all content
matches); signature-verified (every present signature is valid); and
trusted (signed by a configured key). A malformed or invalid signature is an
error even when trust is not required. Signatures do not provide freshness
or rollback protection by themselves; release statements (§8.1) do.

### 8.1 Release statements

A reference descriptor MAY carry a `release` object: the publisher's claim
that the snapshot is release `sequence` of channel `channel` (the reference
name). `issued` and `expires` are seconds since the Unix epoch; `expires` is
optional. `platforms` lists `<os>-<arch>` names (lowercase ASCII letters,
digits, `-` and `_`; `os` and `arch` as Rust's `std::env::consts`, for
example `linux-x86_64`, `macos-aarch64`, `windows-x86_64`); empty means any,
as does `any`. `min_receiver` is a `MAJOR.MINOR.PATCH` version.
A publisher sets `sequence` to one more than the higher of the sequence of
the statement the reference held and the last sequence it published to that
channel itself (so a stale read cannot reuse a number), or 1. A statement
MAY carry several signatures, one per key; co-signers add theirs to the
statement unchanged.

Each signature is Ed25519 over

```
"websnap-release-v1" || 0x00 || snapshot_id (32 bytes)
  || str(channel) || u64(sequence) || u64(issued) || u64(expires or 0)
  || u64(number of platforms) || str(platform)...
  || str(min_receiver or "")
```

where `u64` is 8 bytes big-endian and `str(s)` is `u64(len(s))` followed by
the UTF-8 bytes. A reader of `refs/<name>.snap.json`, before fetching
anything else:

1. verifies every release signature (an invalid one is an error);
2. rejects a statement whose `channel` is not `<name>`, whose `expires`
   has passed, or, when the reader sets a maximum age, that was issued
   longer ago than that;
3. counts the distinct trusted keys that signed it; the statement is
   trusted when they reach the reader's threshold (default 1);
4. if it is trusted, rejects it when its sequence is lower than
   the highest it accepted for that source and channel (unless a downgrade
   was explicitly allowed), or equal to it with a different snapshot;
5. once it accepted a trusted statement for a channel, rejects descriptors
   of that channel without one;
6. rejects it if `platforms` excludes the reader's platform or the reader is
   older than `min_receiver`;

and records the accepted sequence after the snapshot was fetched. A reader
MAY keep this state outside its store, so deleting a cache does not reset
it. On first contact with a channel there is nothing to compare with: the
maximum age bounds how old a release can be served then.

### 8.2 Trust roots

A trust root names who signs releases. It is a JSON document:

```json
{
  "format": "websnap-root/1",
  "version": 1,
  "expires": 1798761600,
  "roles": {
    "root":    { "keys": ["ed25519:…", "ed25519:…"], "threshold": 2 },
    "release": { "keys": ["ed25519:…", "ed25519:…", "ed25519:…"], "threshold": 2 }
  },
  "signatures": [{ "key": "ed25519:…", "sig": "…" }]
}
```

`version` starts at 1; `expires` is optional. Each role lists 1 to 64
distinct keys and a threshold between 1 and their number. Each signature is
Ed25519 over

```
"websnap-root-v1" || 0x00 || u64(version) || u64(expires or 0)
  || u64(root threshold) || u64(root key count) || root keys...
  || u64(release threshold) || u64(release key count) || release keys...
```

with each key its 32 raw bytes, in ascending byte order. A root is valid
when a threshold of its own root keys signed it. Version N+1 may replace
version N only when it is valid and a threshold of version N's root keys
also signed it.

A reader pins one root out of band. Reading a bucket, it starts from the
newest root it verified for that bucket and pinned root (or the pinned root),
fetches `roots/<N+1>.root.json` while it exists, accepts each only as a
successor of the one before, keeps the newest, and rejects it if it has
expired. The newest root's release role then gives the trusted keys and
threshold for §8.1, and release statements are required. A key is revoked by
publishing a root without it. Withholding a newer root holds a reader on the
older one only until that root expires.

This borrows root rotation and thresholds from The Update Framework but is
not TUF: there are two roles, no delegations and no separate snapshot or
timestamp roles.

## 9. Test vectors

`spec/test-vectors/vectors.json` lists blob identities, the canonical
manifest and tree encodings and identities of a small tree, chunk boundaries
and chunk identities for profile 1, and an Ed25519 signature from a fixed
seed. `small.snap` is the portable bundle of the same tree.

The chunking input is 1 048 576 bytes from xorshift64 with seed 1: for each
byte, `x ^= x << 13; x ^= x >> 7; x ^= x << 17` on a 64-bit state, then emit
the low 8 bits of `x`.

The small tree is: directory `a`; executable file `a/b.txt` containing
`hello\n`; empty file `c`; symlink `l` with target `a/b.txt`.
