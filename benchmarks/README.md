# WebSnap benchmarks

The harness in this directory measures WebSnap and widely used alternatives
on the same data, the same machine and the same emulated link. It is meant
to be rerun: every number below comes from one run of the commands shown
here, and the raw samples are written as JSON.

## Running

```sh
cargo build --release -p websnap-cli -p websnap-bench

# Local scenarios only
target/release/websnap-bench suite --work /tmp/wsb --websnap target/release/websnap \
  --size 1000000000 --reps 3 --groups local --out results.json

# With network scenarios: an SSH server that has the same websnap binary on
# its PATH (or in WEBSNAP_REMOTE_COMMAND) and accepts the given key
target/release/websnap-bench suite --work /tmp/wsb --websnap target/release/websnap \
  --size 1000000000 --reps 3 --ssh user@127.0.0.1:22 --ssh-key ~/.ssh/bench \
  --rtt-ms 20 --mbps 100 --out results.json > results.md
```

`--work` must be empty or absent and on the filesystem you want to measure.
The suite prints a Markdown table on stdout, progress on stderr and, with
`--out`, every sample with wall time, CPU time and peak RSS (from GNU
`time`, when present) and transferred bytes.

Other subcommands: `gen DIR` creates a dataset, `mutate DIR` applies edits to
one, and `netem --target host:port` runs the link emulator on its own.

## Method

**Dataset.** `gen` deterministically creates a synthetic web release (seed
1): about 55% minified-looking JavaScript bundles with content-hashed names
and their source maps, 35% incompressible media and 10% small JSON, CSS,
HTML, SVG and text files, plus an `index.html` that references every bundle.
At `--size 1000000000` this is 1,000,020,684 bytes in 24,782 files.

**Next release.** `mutate` derives the successor the way a one-line source
change does with a bundler: it inserts a short statement into one bundle,
which renames the bundle and its source map by the new content hash, and
rewrites `index.html`. This is the "1 GB Challenge": a 1 GB release
followed by a release that differs by one edit.

**Repetitions.** Each scenario runs `--reps` times after an untimed setup
step that recreates its starting state; `sync` runs before each timed
command. The tables report the median and the range. Page caches are not
dropped (that needs root), so local reads are warm for every tool alike.

**Link.** The network scenarios go through a userspace TCP proxy
(`src/netem.rs`) that adds half the round-trip time in each direction and
paces each direction to the given rate. It counts the bytes it carries in
both directions; that is the "wire" column, including SSH overhead. Kernel
traffic control (`tc netem`) was unavailable where these numbers were
taken. The proxy applies identically to every tool, but it is an
approximation of a real link: it does not model loss, reordering or
congestion control interactions.

**Fairness.** Every command is run as a whole process, including SSH
connection setup (measured separately below). WebSnap scenarios include
verification of every received object and, where stated, atomic activation;
the alternatives do not verify end to end, and rsync updates in place.
Notes in each row state what the command guarantees.

**CPU and memory** are those of the local process tree; for network
scenarios the remote side (started over SSH) is not included.

## Results

Environment: 4-core Intel Xeon @ 2.30 GHz, 15 GiB RAM, Linux 6.18, ext4
(reported as `ext2/ext3` by `stat -f`), rsync 3.2.8, zstd 1.5.5, OpenSSH
9.6p1, GNU tar 1.35, websnap 0.1.0. Sender and receiver ran on the same
machine, connected through the link emulator at 20 ms RTT and 100 Mbit/s.
3 repetitions.

### Local

| Scenario | Tool | Median | Range | CPU | Peak RSS | Notes |
|---|---|---:|---:|---:|---:|---|
| pack, cold store | websnap | 2.545 s | 2.498–2.582 | 6.74 s | 45 MiB | chunk, hash, compress, durable store |
| pack, unchanged (rescan) | websnap | 0.597 s | 0.587–0.603 | 1.26 s | 42 MiB | reads and hashes all content |
| pack, next release | websnap | 0.642 s | 0.595–0.681 | 1.31 s | 46 MiB | store holds the previous release |
| restore | websnap | 1.479 s | 1.453–1.543 | 2.35 s | 20 MiB | verified, durable, atomic |
| copy tree | rsync -a | 1.522 s | 1.400–1.567 | 1.97 s | 7 MiB | no verification |
| archive | tar \| zstd -3 -T0 | 1.531 s | 1.529–1.692 | 5.27 s | 112 MiB | |
| extract | zstd -d \| tar | 1.525 s | 1.517–1.545 | 2.83 s | 7 MiB | no verification |

### Network (20 ms RTT, 100 Mbit/s)

| Scenario | Tool | Median | Range | Wire | Notes |
|---|---|---:|---:|---:|---|
| cold distribution | websnap push | 50.943 s | 50.849–51.064 | 579.7 MiB | verified and activated |
| cold distribution | rsync -az | 48.657 s | 48.654–48.659 | 574.6 MiB | |
| cold distribution | tar \| zstd -3 \| ssh | 48.391 s | 48.389–48.409 | 572.8 MiB | |
| next release | websnap push --activate | 1.485 s | 1.473–2.120 | 64.4 KiB | v2 verified, materialized and activated atomically |
| next release | websnap push | 0.527 s | 0.522–0.560 | 64.4 KiB | v2 verified in the store, not materialized |
| next release | rsync -az --delete | 1.125 s | 1.096–1.129 | 767.4 KiB | in place, size and mtime quick check |
| next release | rsync -az --delete -c | 1.460 s | 1.436–1.485 | 1156.5 KiB | in place, full checksums |
| identical release | websnap push --activate | 0.689 s | 0.539–0.770 | 8146 B | already active |
| identical release | rsync -az --delete | 1.077 s | 1.074–1.082 | 561.3 KiB | quick check |
| SSH connection setup | ssh true | 0.344 s | | | included in every row above |

## Reading the results

- **Next release.** WebSnap sends 64.4 KiB for the one-edit successor of a
  1 GB release: the changed bundle and the manifest delta. rsync sends
  767 KiB with its quick check and 1.16 MiB with checksums, mostly per-file
  metadata. Without activation the push completes in 0.53 s, of which
  0.34 s is SSH setup.
- **Activation costs time.** Materializing a 1 GB release as a new directory
  and switching to it atomically takes about 1 s more than updating files in
  place. Unchanged files are reused from the active release, but every file
  is still written to a fresh directory. rsync in place is faster here
  (1.13 s against 1.49 s) and does not offer an atomic switch or rollback.
- **Cold distribution** is network-bound for all three tools. WebSnap is
  4.7% slower than rsync and sends 0.9% more bytes. It verifies and
  activates, and its sender starts by sending objects as stored, then
  switches to whole-batch compression after it has measured the link
  (spec/transfer.md, "Packed batches"). Before batch compression was added,
  the same scenario took 56.5 s and 643.7 MiB.
- **Local packing** of a cold 1 GB release takes 2.5 s on 4 cores; repacking
  an unchanged or slightly changed tree takes about 0.6 s, dominated by
  reading and hashing every file. Modification times are deliberately not
  trusted as proof that content is unchanged.
- **Restore** matches a plain copy while verifying every object and syncing
  before an atomic rename.

## Not measured

- Real wide-area links, packet loss, and high-latency satellite or mobile
  links.
- Cold page caches and spinning disks.
- macOS and Windows hosts.
- casync, desync, OSTree, Docker layer pulls and similar content-addressed
  tools. Comparisons with them would be valuable; none were run, so none
  are claimed.
- Static HTTP retrieval (`websnap pull https://…`) against a real server
  or CDN.
