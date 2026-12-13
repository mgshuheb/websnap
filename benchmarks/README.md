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
one, and `netem --target host:port` runs the link emulator on its own; with
`--report-ms N` it prints the bytes it has carried every N milliseconds.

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

Environment: 4-core Intel Xeon @ 2.30 GHz, 15 GiB RAM, Linux 6.18, ext4,
rsync 3.2.8, zstd 1.5.5, OpenSSH 9.6p1, GNU tar 1.35, websnap 0.1.0. Sender
and receiver ran on the same machine, connected through the link emulator at
20 ms RTT and 100 Mbit/s. 3 repetitions. The tables come from one complete
run; a second run of the network group is quoted where it differs.

### Local

| Scenario | Tool | Median | Range | CPU | Peak RSS | Notes |
|---|---|---:|---:|---:|---:|---|
| pack, cold store | websnap | 2.567 s | 2.403–2.699 | 6.83 s | 49 MiB | chunk, hash, compress, durable store |
| pack, unchanged (rescan) | websnap | 0.751 s | 0.660–0.786 | 1.41 s | 45 MiB | reads and hashes all content |
| pack, next release | websnap | 0.671 s | 0.611–0.686 | 1.45 s | 44 MiB | store holds the previous release |
| restore | websnap | 1.600 s | 1.592–1.609 | 2.42 s | 21 MiB | verified, durable, atomic |
| copy tree | rsync -a | 1.516 s | 1.484–1.946 | 2.03 s | 7 MiB | no verification |
| archive | tar \| zstd -3 -T0 | 1.705 s | 1.616–1.754 | 5.66 s | 107 MiB | |
| extract | zstd -d \| tar | 1.721 s | 1.705–1.776 | 3.35 s | 7 MiB | no verification |

### Network (20 ms RTT, 100 Mbit/s)

| Scenario | Tool | Median | Range | Wire | Notes |
|---|---|---:|---:|---:|---|
| cold distribution | websnap push --activate | 49.784 s | 49.716–49.841 | 579.7 MiB | verified and activated |
| cold distribution | rsync -az | 48.693 s | 48.688–48.708 | 574.6 MiB | |
| cold distribution | tar \| zstd -3 \| ssh | 48.413 s | 48.401–48.418 | 572.8 MiB | |
| next release | websnap push --activate | 0.829 s | 0.816–0.849 | 64.5 KiB | v1 active, two older releases kept (the default); v2 verified and activated atomically |
| next release, no older release directory | websnap push --activate | 1.317 s | 1.308–2.549 | 64.4 KiB | only v1 present, so v2 is written in full |
| next release | websnap push | 0.587 s | 0.555–0.589 | 64.4 KiB | v2 verified in the store, not activated |
| next release | rsync -az --delete | 1.142 s | 1.102–1.161 | 767.4 KiB | in place, size and mtime quick check |
| next release | rsync -az --delete -c | 1.506 s | 1.506–1.533 | 1156.5 KiB | in place, full checksums |
| identical release | websnap push --activate | 1.086 s | 0.773–1.509 | 8146 B | already active |
| identical release | rsync -az --delete | 1.075 s | 1.070–1.084 | 561.3 KiB | quick check |
| SSH connection setup | ssh true | 0.335 s | | | included in every row above |

The second network run measured 49.764 s for cold distribution, 0.885 s
(0.808–1.202) for the next release, 1.964 s (1.322–2.743) without an older
release directory, and 0.625 s (0.564–0.705) for the identical release;
rsync's rows were within 3% of the first run. Rows whose time is dominated by
flushing to disk vary the most between runs.

### Delta tools (no network)

A separate run of `--groups delta --size 1000000000 --reps 3` on a 4-core
Intel Xeon @ 2.10 GHz, Linux 6.18, ext4, xdelta3 3.0.11, zsync 0.6.2,
casync 2, GNU tar 1.35. For the same v1 → v2 pair as above, each tool
produces an update for a receiver holding v1, and the receiver applies it.
"Bytes" is the size of the update: the `.snap.delta` file, the VCDIFF file,
everything the local HTTP server sent to zsync (control file included), and
the compressed chunks casync added to its store plus the new index. xdelta3
and zsync work on deterministic tarballs (`tar --sort=name --mtime=@0`) of
each release; tarring is not timed.

| Step | Tool | Median | Range | CPU | Peak RSS | Bytes | Notes |
|---|---|---:|---:|---:|---:|---:|---|
| produce | websnap | 0.71 s | 0.70–0.90 | 1.48 s | 41 MB | 1,531,093 | pack v2 into a store holding v1, export a `.snap.delta` |
| apply | websnap | 3.32 s | 2.43–5.36 | 3.75 s | 30 MB | 1,531,093 | import, then restore the 1 GB tree, verified and synced |
| produce | xdelta3 | 4.94 s | 4.65–5.19 | 4.84 s | 1.6 GB | 5,101 | VCDIFF of v2.tar against v1.tar, 1 GiB source window |
| apply | xdelta3 | 2.30 s | 2.05–3.50 | 2.26 s | 1.0 GB | 5,101 | decode v2.tar; not untarred |
| produce | zsyncmake | 3.47 s | 3.45–3.69 | 3.43 s | 2 MB | 1,990,609 | control file for v2.tar |
| apply | zsync | 4.47 s | 4.34–5.10 | 4.43 s | 11 MB | 2,035,665 | range requests over local HTTP; SHA-1 of v2.tar checked; not untarred |
| produce | casync | 6.87 s | 6.84–6.89 | 6.80 s | 7 MB | 1,077,420 | chunk v2 into a store holding v1 |
| apply | casync | 15.37 s | 13.93–15.83 | 13.54 s | 18 MB | 1,077,420 | extract the v2 tree, seeded with v1 |

Byte counts are exact, from the JSON output; CPU time and peak RSS are the
medians of the samples.

## Reading the results

- **Next release.** WebSnap sends 64.5 KiB for the one-edit successor of a
  1 GB release: the changed bundle and the manifest delta. rsync sends
  767 KiB with its quick check and 1.16 MiB with checksums, mostly per-file
  metadata. Activated atomically, the release is live in 0.83 s against
  1.14 s for rsync updating in place, which offers no atomic switch and no
  rollback. Of WebSnap's time, 0.34 s is SSH connection setup.
- **How activation stays cheap.** A release root keeps its three most
  recently activated release directories. Activation recycles the oldest:
  it hashes every file in it again (timestamps and sizes prove nothing),
  rewrites only what differs and flushes only that. Without an older
  directory, as on the second release a server ever receives, the whole
  release is written and flushed: 1.3–2.7 s here.
- **Cold distribution** is network-bound for all three tools. WebSnap is
  2.2% slower than rsync and sends 0.9% more bytes, while verifying every
  object and activating atomically. Files are written as soon as their
  content arrives, so little remains to do after the last byte. Its sender
  starts by sending objects as stored, then switches to whole-batch
  compression after measuring the link (spec/transfer.md, "Packed
  batches"). Before batch compression and the overlapped build, the same
  scenario took 56.5 s and sent 643.7 MiB.
- **Local packing** of a cold 1 GB release takes 2.6 s on 4 cores; repacking
  an unchanged or slightly changed tree takes about 0.7 s, dominated by
  reading and hashing every file. Modification times are deliberately not
  trusted as proof that content is unchanged.
- **Restore** is within 6% of a plain copy while verifying every object and
  syncing before an atomic rename.
- **Against delta tools, websnap's update file is not the smallest.**
  xdelta3 needs 5.0 KiB for this change because it encodes byte-level
  differences, including the renamed paths inside the tarball. It held 1.6 GB
  in memory to produce the delta and 1.0 GB to apply it, and its output is a
  tarball that still has to be unpacked. casync's new chunks come to
  1.03 MiB, and zsync fetched 1.94 MiB. websnap's `.snap.delta` is 1.46 MiB,
  almost all of it the complete manifest of 24,782 files: the bundle format
  carries the whole manifest, while `push` and `pull` over the transfer
  protocol send a manifest delta (64.5 KiB in total for the same change,
  above). Sending a manifest delta in `.snap.delta` bundles too is the
  obvious improvement. websnap was the fastest to produce the update and
  the only one whose apply step ends with the verified tree in place; the
  others either need an unpack step (xdelta3, zsync) or took longer
  (casync, 15.4 s).

## Not measured

- Real wide-area links, packet loss, and high-latency satellite or mobile
  links.
- Cold page caches and spinning disks.
- macOS and Windows hosts.
- desync, OSTree, Docker layer pulls and similar content-addressed tools.
  casync, xdelta3 and zsync are compared above, locally and without a
  network; none of them was run over the emulated link.
- Static HTTP retrieval (`websnap pull https://…`) against a real server
  or CDN.
