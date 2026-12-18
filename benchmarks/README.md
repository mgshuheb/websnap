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

# A Rails application: three real releases built from examples/rails (needs
# Ruby, Bundler and rubygems.org), over the same kind of SSH server
benchmarks/rails.sh /tmp/wsr --ssh user@127.0.0.1:22 --ssh-key ~/.ssh/bench \
  --reps 3 --rtt-ms 20 --mbps 100 --out rails.json
```

Fleet deploys, one release rolled out to many real hosts (see
[Fleet deploys](#fleet-deploys)):

```sh
# hosts.txt: one host per line, "user@host[:port] lan-address [remote-dir]"
PUBLISH=s3://bucket/fleet SSH_KEY=~/.ssh/bench \
  benchmarks/fleet.sh hosts.txt build/r1 build/r2 > fleet.md

# Dry run of the same script on this machine: N hosts as directories
# behind an emulated uplink, the bucket served over an emulated link
benchmarks/fleet-local.sh build/r1 build/r2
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

Environment: 4-core Intel Xeon @ 2.10 GHz, 15 GiB RAM, Linux 6.18, ext4,
rsync 3.2.8, zstd 1.5.5, OpenSSH 9.6p1, GNU tar 1.35, xdelta3 3.0.11,
zsync 0.6.2, casync 2, websnap 0.1.0. Sender and receiver ran on the same
machine, connected through the link emulator at 20 ms RTT and 100 Mbit/s.
Every table below comes from one complete run (2026-12-13) of:

```sh
websnap-bench suite --size 1000000000 --reps 3 --groups local,network,delta \
  --ssh root@127.0.0.1:2222 --rtt-ms 20 --mbps 100
```

Its raw samples are in [results/2026-12-13-suite.json](results/2026-12-13-suite.json).

An earlier run on a 2.30 GHz machine of the same kind took about a quarter
less time in the local scenarios for every tool, rsync and tar included;
compare rows within one run, not across machines.

### Local

| Scenario | Tool | Median | Range | CPU | Peak RSS | Notes |
|---|---|---:|---:|---:|---:|---|
| pack, cold store | websnap | 3.320 s | 3.240–3.749 | 8.76 s | 43 MiB | chunk, hash, compress, durable store |
| pack, unchanged (rescan) | websnap | 1.015 s | 0.773–1.094 | 1.60 s | 41 MiB | reads and hashes all content |
| pack, next release | websnap | 0.861 s | 0.794–0.962 | 1.82 s | 32 MiB | store holds the previous release |
| restore | websnap | 1.591 s | 1.578–1.835 | 2.60 s | 28 MiB | verified, durable, atomic |
| copy tree | rsync -a | 2.018 s | 1.923–2.448 | 2.59 s | 7 MiB | no verification |
| archive | tar \| zstd -3 -T0 | 2.183 s | 2.000–2.215 | 7.27 s | 105 MiB | |
| extract | zstd -d \| tar | 2.152 s | 1.953–2.277 | 3.90 s | 6 MiB | no verification |

### Network (20 ms RTT, 100 Mbit/s)

| Scenario | Tool | Median | Range | Wire | Notes |
|---|---|---:|---:|---:|---|
| cold distribution | websnap push --activate | 49.897 s | 49.868–50.306 | 579.7 MiB | verified and activated |
| cold distribution | rsync -az | 48.688 s | 48.685–48.729 | 574.6 MiB | |
| cold distribution | tar \| zstd -3 \| ssh | 48.445 s | 48.421–48.456 | 572.8 MiB | |
| next release | websnap push --activate | 0.992 s | 0.924–1.035 | 64.5 KiB | v1 active, two older releases kept (the default); v2 verified and activated atomically |
| next release, no older release directory | websnap push --activate | 1.720 s | 1.702–1.767 | 64.4 KiB | only v1 present, so v2 is written in full |
| next release | websnap push | 0.691 s | 0.670–0.710 | 64.4 KiB | v2 verified in the store, not activated |
| next release | rsync -az --delete | 1.306 s | 1.250–1.312 | 769.3 KiB | in place, size and mtime quick check |
| next release | rsync -az --delete -c | 1.754 s | 1.723–2.578 | 1158.4 KiB | in place, full checksums |
| identical release | websnap push --activate | 0.659 s | 0.589–0.835 | 8146 B | already active |
| identical release | rsync -az --delete | 1.188 s | 1.159–1.203 | 563.2 KiB | quick check |
| SSH connection setup | ssh true | 0.368 s | | | included in every row above |

### Delta tools (no network)

For the same v1 → v2 pair, each tool produces an update for a receiver
holding v1, and the receiver applies it. "Bytes" is the size of the update:
the `.snap.delta` file, the VCDIFF file, everything the local HTTP server
sent to zsync (control file included), and the compressed chunks casync
added to its store plus the new index. xdelta3 and zsync work on
deterministic tarballs (`tar --sort=name --mtime=@0`) of each release;
tarring is not timed.

| Step | Tool | Median | Range | CPU | Peak RSS | Bytes | Notes |
|---|---|---:|---:|---:|---:|---:|---|
| produce | websnap | 0.854 s | 0.817–0.949 | 1.76 s | 41 MiB | 57,878 | pack v2 into a store holding v1, export a `.snap.delta` (manifest as a delta against v1) |
| apply | websnap | 2.930 s | 2.670–3.284 | 4.51 s | 29 MiB | 57,878 | import, then restore the 1 GB tree, verified and synced |
| produce | xdelta3 | 6.167 s | 4.876–7.010 | 5.98 s | 1529 MiB | 5,101 | VCDIFF of v2.tar against v1.tar, 1 GiB source window |
| apply | xdelta3 | 2.320 s | 2.045–2.866 | 2.27 s | 982 MiB | 5,101 | decode v2.tar; not untarred |
| produce | zsyncmake | 3.308 s | 3.211–3.431 | 3.28 s | 2 MiB | 1,990,609 | control file for v2.tar |
| apply | zsync | 4.726 s | 4.693–5.047 | 4.67 s | 11 MiB | 2,035,665 | range requests over local HTTP; SHA-1 of v2.tar checked; not untarred |
| produce | casync | 7.117 s | 7.084–7.184 | 7.07 s | 7 MiB | 1,077,109 | chunk v2 into a store holding v1 |
| apply | casync | 13.991 s | 13.295–14.217 | 12.47 s | 18 MiB | 1,077,109 | extract the v2 tree, seeded with v1 |

Byte counts are exact, from the JSON output; CPU time and peak RSS are the
medians of the samples.

### Rails application

Three successive releases of [examples/rails](../examples/rails) (Rails
8.1.4.1, Ruby 3.3.6, Bundler 4.0.18), each built with vendored gems
(`BUNDLE_DEPLOYMENT`) and precompiled assets and cut down to what the Rails
preset packs (its exclusions: `log/`, `tmp/`, `storage/`, keys and so on):

1. **first deploy**: 81,137,584 bytes in 4,773 files, almost all of it
   `vendor/bundle` (15.8 MB of that is Bundler's gem cache);
2. **view and migration**: one view edited, one migration added;
3. **gem update**: puma 8.1.4 to 8.2.0, a gem with a native extension,
   installed and the old version cleaned away.

The releases are built one after another in the same workspace, so files a
change does not touch keep their modification times, as in a cached CI
workspace or on a build server. That is rsync's best case. Each later
release goes to a destination holding the earlier ones, the last active.
Two rsync baselines: updating the live tree in place, and a new release
directory with unchanged files hard-linked from the previous one
(`--link-dest`), the rsync way of keeping releases side by side as
Capistrano does. Same machine, link and repetitions as above, from one run
(2026-12-13) of:

```sh
benchmarks/rails.sh /tmp/wsr --ssh root@127.0.0.1:2222 --ssh-key ~/.ssh/bench \
  --reps 3 --rtt-ms 20 --mbps 100 --out rails.json
```

Raw samples: [results/2026-12-13-rails.json](results/2026-12-13-rails.json)
(release directories shortened to their names).

| Release | Tool | Median | Range | Wire | Notes |
|---|---|---:|---:|---:|---|
| first deploy | websnap push --activate | 3.431 s | 3.425–3.472 | 32.6 MiB | empty destination; verified and activated |
| first deploy | rsync -az | 3.457 s | 3.449–3.468 | 34.6 MiB | empty destination |
| first deploy | tar \| zstd -3 \| ssh | 3.293 s | 3.293–3.313 | 34.7 MiB | empty destination |
| view and migration | websnap push --activate | 0.633 s | 0.629–0.663 | 9,226 B | verified and activated atomically |
| view and migration | rsync -az --delete --link-dest | 1.229 s | 1.129–1.230 | 171.6 KiB | new release directory |
| view and migration | rsync -az --delete | 0.751 s | 0.738–0.763 | 171.6 KiB | in place, not atomic |
| gem update | websnap push --activate | 0.634 s | 0.633–0.638 | 859.7 KiB | verified and activated atomically |
| gem update | rsync -az --delete --link-dest | 1.190 s | 1.119–1.224 | 1074.5 KiB | new release directory |
| gem update | rsync -az --delete | 0.869 s | 0.840–0.878 | 1075.0 KiB | in place, not atomic |

Packing, on the same machine (`websnap pack`, CPU time and peak RSS as
medians):

| Release | Median | Range | CPU | Peak RSS | Stored | Notes |
|---|---:|---:|---:|---:|---:|---|
| first deploy | 0.277 s | 0.274–0.281 | 0.71 s | 26 MiB | 36,069,679 B in 5,225 objects | cold store |
| view and migration | 0.094 s | 0.090–0.110 | 0.18 s | 21 MiB | 316 B in 2 objects | store holds the previous release |
| gem update | 0.109 s | 0.098–0.117 | 0.22 s | 22 MiB | 862,214 B in 66 objects | store holds the previous release |

Building the releases (`bundle install`, `assets:precompile`) is not timed:
it is the same whichever tool ships the result.

## Reading the results

- **Next release.** WebSnap sends 64.5 KiB for the one-edit successor of a
  1 GB release: the changed bundle, its source map, `index.html` and the
  manifest delta. rsync sends 769 KiB with its quick check and 1.13 MiB with
  checksums, mostly per-file metadata. Activated atomically, the release is
  live in 0.99 s against 1.31 s for rsync updating in place, which offers no
  atomic switch and no rollback. Of WebSnap's time, 0.37 s is SSH connection
  setup.
- **How activation stays cheap.** A release root keeps its three most
  recently activated release directories. Activation recycles the oldest:
  it hashes every file in it again (timestamps and sizes prove nothing),
  rewrites only what differs and flushes only that. Without an older
  directory, as on the second release a server ever receives, the whole
  release is written and flushed: 1.7 s here.
- **Identical release.** Pushing what is already active costs 8 KiB and
  0.66 s; rsync's quick check sends 563 KiB and takes 1.19 s.
- **Cold distribution** is network-bound for all three tools. WebSnap is
  2.5% slower than rsync and sends 0.9% more bytes, while verifying every
  object and activating atomically. Files are written as soon as their
  content arrives, so little remains to do after the last byte. Its sender
  starts by sending objects as stored, then switches to whole-batch
  compression after measuring the link (spec/transfer.md, "Packed
  batches"). Before batch compression and the overlapped build, the same
  scenario took 56.5 s and sent 643.7 MiB.
- **Local packing** of a cold 1 GB release takes 3.3 s on 4 cores; repacking
  an unchanged or slightly changed tree takes 0.9–1.0 s, dominated by
  reading and hashing every file. Modification times are deliberately not
  trusted as proof that content is unchanged.
- **Restore** took 1.59 s against 2.02 s for `rsync -a` copying the same
  tree, while verifying every object and syncing before an atomic rename.
  Page caches were warm for both.
- **A Rails release** with a view and a migration changed costs WebSnap
  9 KiB on the wire, the two changed files plus the manifest delta, against
  172 KiB for rsync, which sends metadata for 4,774 files. It is live in
  0.63 s against 0.75 s for rsync in place and 1.23 s for rsync into a new
  release directory. A puma update sends 860 KiB (66 new objects) against
  1.05 MiB, in 0.63 s against 0.87 s and 1.19 s. The first deploy is
  network-bound for every tool: WebSnap is 0.8% faster than rsync and 4% slower
  than tar, and sends 6% fewer bytes than either. Part of that is
  duplicate content: 110 files holding 4.97 MB repeat other files in the
  tree (Bundler keeps each compiled extension in two places), and WebSnap
  stores and sends each content once.
- **Against delta tools, websnap's update file is not the smallest.**
  xdelta3 needs 5.0 KiB for this change because it encodes byte-level
  differences, including the renamed paths inside the tarball. It held
  1.5 GiB in memory to produce the delta and almost 1 GiB to apply it, and
  its output is a tarball that still has to be unpacked. websnap's
  `.snap.delta` is 56.5 KiB: the changed content plus the manifest of 24,782
  files as a delta against v1's manifest (before bundles carried manifest
  deltas it was 1.46 MiB, almost all of it the complete manifest). casync's
  new chunks come to 1.03 MiB, and zsync fetched 1.94 MiB. websnap was the
  fastest to produce the update (0.85 s, against 3.3–7.1 s) and the only
  one whose apply step ends with the verified tree in place; the others
  either need an unpack step (xdelta3, zsync) or took longer (casync, 14.0 s).

## Fleet deploys

`benchmarks/fleet.sh` rolls the same two releases out to every host in a
list, five ways, and times each from start until every host has the release
in place:

- **push**: `websnap push --activate` from the deploying machine to each
  host over SSH, all hosts at once.
- **rsync**: `rsync -az --delete` from the deploying machine into a new
  release directory on each host, with `--link-dest` to the previous one.
- **bucket**: `websnap push` to a bucket once, then every host runs
  `websnap sync` from it.
- **share**: as bucket, but the first host syncs, then serves with
  `websnap share` while the others sync with `--peer` pointing at it.
- **mesh**: `websnap distribute`. The deploying machine serves the release
  as the fleet's origin node over mutual TLS; two seeds fetch from it and
  every host fetches from the others as objects arrive (`websnap mesh
  serve` on each host, with credentials the script issues for the run).
  Needs `MESH_ORIGIN`, the address hosts reach this machine at.

Each strategy deploys release 1 to clean hosts, then release 2. Afterwards
every host is checked: `websnap current` must name the release, and for rsync
a digest of the tree must match the source. The script reports bytes sent
from the deploying machine (SSH and rsync counters), from the bucket and
between hosts (`sync --json`), and writes every measurement as a JSON line.

The hosts need `websnap` (the same version) and `rsync` installed and SSH
access with a key; the script checks both and installs nothing. For the
bucket and share strategies the hosts need read access to the bucket: its
credentials, or `PULL` set to an HTTPS URL that serves it. For share they
must reach the first host on `SHARE_PORT` (8417).

**No results from real hosts are published yet.** `benchmarks/fleet-local.sh`
runs the script on one machine: hosts are directories reached over SSH
through a 40 ms, 100 Mbit/s uplink that all hosts share, the bucket is a
local HTTP server behind a shared 20 ms, 1 Gbit/s link, and for mesh the
deploying machine's server sits behind its own 40 ms, 100 Mbit/s link.
Traffic between hosts is not shaped, and all hosts share one CPU and disk,
so its times say little about a real fleet, and they favour share and mesh,
whose hosts exchange most bytes over unshaped loopback. It checks that the
script works. One dry run with 8 hosts and the Rails releases r1 and r2:

| Strategy | Release | All live (s) | From the deploying machine | From the bucket | Between hosts |
|---|---|---:|---:|---:|---:|
| push | first deploy | 22.4 | 260.1 MiB | — | — |
| push | next release | 2.1 | 9,920 B | — | — |
| rsync | first deploy | 23.9 | 276.1 MiB | — | — |
| rsync | next release | 1.6 | 1,303.4 KiB | — | — |
| bucket | first deploy | 24.4 | — | 275.4 MiB | — |
| bucket | next release | 1.8 | — | 2,039.2 KiB | — |
| share | first deploy | 48.0 | — | 43.4 MiB | 232.0 MiB |
| share | next release | 3.3 | — | 260.7 KiB | 1,784.3 KiB |
| mesh | first deploy | 8.0 | 56.7 MiB | — | 218.7 MiB |
| mesh | next release | 2.5 | 510.9 KiB | — | 1,532.8 KiB |

The byte counts do not depend on the machine. With share, the bucket served
about one host's worth of data and the hosts the rest; share waits for the
first host to finish before the others start. With mesh, the deploying
machine sent less than two hosts' worth (its two seeds' share, minus what
they took from each other), and every host started at once, fetching
objects from others while they were still arriving. For the next release
a sync costs more than a push, about 255 KiB per host against about
1.2 KiB: a push negotiates with the host and sends only what it is
missing, while a sync fetches the new release's manifest and index objects
whole. Mesh sends those to the two seeds only.

### Simulated fleets

`websnap-bench sim` is a deterministic discrete-event model of distribution
to many nodes (full, direct from the origin, a static fan-out tree and mesh
variants), with seed loss, churn, slow nodes, origin outages and
partitions. Its output is a simulation, not a measurement, and says so;
the model and its limitations are described at the top of
`benchmarks/src/sim.rs`. From `sim --scenario scale --max-nodes 10000` (a
1 GB artifact with about 100 MB missing per node, 1 Gbit/s per node and at
the origin, two seeds):

| Nodes | Direct: all done (s) | Mesh: all done (s) | Direct: origin MB | Mesh: origin MB |
|---:|---:|---:|---:|---:|
| 10 | 8.1 | 4.3 | 1,007 | 201 |
| 100 | 80.6 | 12.9 | 10,066 | 201 |
| 1,000 | 805.7 | 19.4 | 100,663 | 201 |
| 10,000 | 8,056.8 | 28.0 | 1,006,633 | 201 |

Mesh here is `mesh:rarest:load`. In the same model a static tree beats it
in several scenarios, direct from a 10 Gbit/s origin is faster up to about
10 nodes, and sources that serve their queue rarest object first
(`mesh:rarest:load:rq`, not what `mesh serve` does) cut the 10,000-node time
to 9.7 s. With three regions, region-aware source choice
(`mesh:rarest:load-topo`) cut cross-region traffic from 20.4 GB to 2.0 GB.

## Not measured

- Fleet deploys and Mesh on real hosts (see [Fleet deploys](#fleet-deploys));
  fleets larger than 8 hosts only in simulation.
- Real wide-area links, packet loss, and high-latency satellite or mobile
  links.
- Cold page caches and spinning disks.
- macOS and Windows hosts.
- desync, OSTree, Docker layer pulls and similar content-addressed tools.
  casync, xdelta3 and zsync are compared above, locally and without a
  network; none of them was run over the emulated link.
- Static HTTP retrieval (`websnap pull https://…`) against a real server
  or CDN.
