#!/usr/bin/env bash
# Fleet deploy benchmark: one release rolled out to many hosts, five ways,
# timed until every host has it in place and checked.
#
#   push    websnap push --activate from this machine to every host over SSH
#   rsync   rsync -az --delete --link-dest from this machine into a new
#           release directory on every host, as rsync-based deploys do
#   bucket  websnap push to a bucket once, then every host syncs from it
#   share   as bucket, but one host syncs first and serves the others
#           (websnap share; the others sync with --peer)
#   mesh    websnap distribute: this machine serves the release as the
#           fleet's origin node over mutual TLS, seeds fetch from it and
#           the other hosts mostly from each other (websnap mesh serve)
#
# Each strategy deploys release 1 to clean hosts, then release 2. Every
# host's result is checked afterwards: the active release for websnap, a
# digest of the tree for rsync.
#
# Usage: benchmarks/fleet.sh HOSTS RELEASE1 RELEASE2
#
# HOSTS has one host per line: SSH_TARGET LAN_ADDRESS [REMOTE_DIR]
#   SSH_TARGET   user@host or user@host:port
#   LAN_ADDRESS  where the other hosts reach this one (for share and mesh)
#   REMOTE_DIR   work directory on the host (default: $REMOTE_DIR)
# The first host is the one that shares in the share strategy.
#
# Environment:
#   PUBLISH         bucket to publish to (s3://..., gs://..., file://...)
#   PULL            what hosts sync from: the same bucket URL (the hosts
#                   need its credentials), or the http(s) base URL it is
#                   served at (default: PUBLISH)
#   PULL_FLAGS      extra flags for the hosts' sync, e.g. --allow-http
#   SSH_KEY         private key for the hosts
#   SSH_OPTS        extra ssh options (default: -o BatchMode=yes)
#   REMOTE_WEBSNAP  websnap on the hosts (default: websnap); never installed
#                   by this script
#   REMOTE_DIR      default work directory (default: /tmp/websnap-fleet)
#   SHARE_PORT      port for websnap share (default: 8417)
#   MESH_ORIGIN     ADDR:PORT the hosts reach this machine at (for mesh)
#   MESH_LISTEN     ADDR:PORT this machine serves on (default: MESH_ORIGIN)
#   MESH_PORT       first host's mesh port; host i uses MESH_PORT+i
#                   (default: 8418)
#   MESH_SEEDS      seeds for mesh (default: 2)
#   STRATEGIES      comma-separated subset (default: push,rsync,bucket,share,
#                   and mesh when MESH_ORIGIN is set)
#   REPS            repetitions (default: 3)
#   OUT             results as JSON lines (default: fleet-results.jsonl)
#   WEBSNAP_BIN     local websnap (default: target/release/websnap)
#
# Needs bash 5.0+, ssh, rsync and python3 here, and websnap, rsync and
# sha256sum (or shasum) on the hosts.
set -euo pipefail

# EPOCHREALTIME (bash 5.0) times each step; the C locale keeps its decimal
# point a point for the arithmetic below.
if ((BASH_VERSINFO[0] < 5)); then
  echo "bash 5.0 or newer is needed" >&2
  exit 2
fi
export LC_ALL=C
[[ $# -eq 3 ]] || { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 2; }
hosts_file="$1" rel1="$(cd "$2" && pwd)" rel2="$(cd "$3" && pwd)"
repo="$(cd "$(dirname "$0")/.." && pwd)"
websnap="${WEBSNAP_BIN:-$repo/target/release/websnap}"
remote_websnap="${REMOTE_WEBSNAP:-websnap}"
default_dir="${REMOTE_DIR:-/tmp/websnap-fleet}"
share_port="${SHARE_PORT:-8417}"
reps="${REPS:-3}"
out="${OUT:-fleet-results.jsonl}"
mesh_origin="${MESH_ORIGIN:-}"
mesh_listen="${MESH_LISTEN:-$mesh_origin}"
mesh_port="${MESH_PORT:-8418}"
mesh_seeds="${MESH_SEEDS:-2}"
default_strategies=push,rsync,bucket,share
[[ -n "$mesh_origin" ]] && default_strategies+=,mesh
IFS=',' read -r -a strategies <<< "${STRATEGIES:-$default_strategies}"
read -r -a ssh_opts <<< "${SSH_OPTS:--o BatchMode=yes}"
[[ -n "${SSH_KEY:-}" ]] && ssh_opts+=(-i "$SSH_KEY" -o IdentitiesOnly=yes)
read -r -a pull_flags <<< "${PULL_FLAGS:-}"
publish="${PUBLISH:-}"
pull="${PULL:-$publish}"
for s in "${strategies[@]}"; do
  if [[ "$s" == bucket || "$s" == share ]] && [[ -z "$publish" ]]; then
    echo "the $s strategy needs PUBLISH (a bucket); set STRATEGIES=push,rsync to leave it out" >&2
    exit 2
  fi
  if [[ "$s" == mesh ]] && [[ -z "$mesh_origin" ]]; then
    echo "the mesh strategy needs MESH_ORIGIN (where the hosts reach this machine)" >&2
    exit 2
  fi
done

targets=() lans=() dirs=() ports=() logins=()
while read -r target lan dir _; do
  [[ -z "${target:-}" || "$target" == \#* ]] && continue
  targets+=("$target")
  lans+=("${lan:?"$hosts_file: $target needs a LAN address"}")
  dirs+=("${dir:-$default_dir}")
  if [[ "$target" =~ ^(.+):([0-9]+)$ ]]; then
    logins+=("${BASH_REMATCH[1]}") ports+=("${BASH_REMATCH[2]}")
  else
    logins+=("$target") ports+=(22)
  fi
done < "$hosts_file"
n=${#targets[@]}
((n > 0)) || { echo "$hosts_file lists no hosts" >&2; exit 2; }

on() { # on HOST_INDEX COMMAND...: runs a command on a host; arguments are quoted for its shell
  local i=$1
  shift
  ssh "${ssh_opts[@]}" -p "${ports[$i]}" "${logins[$i]}" "$(printf '%q ' "$@")"
}
on_sh() { # on_sh HOST_INDEX SCRIPT: runs a shell script on a host
  ssh "${ssh_opts[@]}" -p "${ports[$1]}" "${logins[$1]}" "$2"
}
now() { echo "$EPOCHREALTIME"; }
# A field of the last JSON line on stdin; a missing one is an error, not 0,
# so that a renamed field cannot turn into a measurement of nothing.
json_field() { python3 -c 'import json,sys
d=json.loads([l for l in sys.stdin.read().splitlines() if l.startswith("{")][-1])
for k in sys.argv[1].split("."): d=d.get(k) if isinstance(d,dict) else None
if d is None: sys.exit("no field " + sys.argv[1] + " in the output")
print(d)' "$1"; }

echo "== checking ${n} hosts"
for ((i = 0; i < n; i++)); do
  v="$(on "$i" "$remote_websnap" --version 2> /dev/null)" || {
    echo "${targets[$i]}: '$remote_websnap --version' failed; install websnap there (this script installs nothing)" >&2
    exit 1
  }
  on "$i" rsync --version > /dev/null || { echo "${targets[$i]}: rsync is missing" >&2; exit 1; }
  echo "${targets[$i]}: $v"
done

work="$(mktemp -d)"
mesh_running=0 share_running=0
share_stop() {
  on_sh 0 "kill \$(cat $(printf '%q' "${dirs[0]}/share.pid")) 2>/dev/null || true"
  share_running=0
}
cleanup() {
  if ((mesh_running)); then mesh_stop; fi
  if ((share_running)); then share_stop; fi
  rm -rf "$work"
}
trap cleanup EXIT
store="$work/store"
id1="$("$websnap" --store "$store" --json pack "$rel1" --name r1 | json_field snapshot)"
id2="$("$websnap" --store "$store" --json pack "$rel2" --name r2 | json_field snapshot)"
digest() { (cd "$1" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -c1-64); }
dig1="$(digest "$rel1")" dig2="$(digest "$rel2")"
# One line: it is quoted for the hosts' login shell, which may be plain sh.
# shellcheck disable=SC2016 # expanded on the host
remote_digest='cd "$1" && if command -v sha256sum >/dev/null; then h=sha256sum; else h="shasum -a 256"; fi; find . -type f -print0 | LC_ALL=C sort -z | xargs -0 $h | $h | cut -c1-64'
printf '%s\n' "release 1: $id1" "release 2: $id2"

record() { # record JSON: one result line
  echo "$1" >> "$out"
}

# Runs `step HOST_INDEX` on every host at once; each writes its seconds
# and bytes to $work/h.<i>. Prints the wall time.
fan_out() {
  local step=$1 t0 pids=() i failed=0
  t0="$(now)"
  for ((i = 0; i < n; i++)); do
    "$step" "$i" > "$work/h.$i" 2> "$work/e.$i" &
    pids+=($!)
  done
  for i in "${!pids[@]}"; do
    wait "${pids[$i]}" || { echo "${targets[$i]}: $step failed: $(tail -3 "$work/e.$i")" >&2; failed=1; }
  done
  ((failed == 0)) || exit 1
  python3 -c "print(f'{$(now) - $t0:.3f}')"
}

# Each host step prints "SECONDS DEPLOYER_BYTES BUCKET_BYTES PEER_BYTES".
step_push() {
  local i=$1 t0 j
  t0="$(now)"
  j="$(WEBSNAP_SSH="ssh ${ssh_opts[*]}" WEBSNAP_REMOTE_COMMAND="$remote_websnap" \
    "$websnap" --store "$store" --json push "$rel_name" "ssh://${logins[$i]}:${ports[$i]}${dirs[$i]}/push" --activate)"
  echo "$(python3 -c "print(f'{$(now) - $t0:.3f}')") $(json_field protocol_bytes <<< "$j") 0 0"
}
step_rsync() {
  local i=$1 t0 s link=()
  [[ "$rel_name" == r2 ]] && link=(--link-dest=../r1)
  t0="$(now)"
  s="$(rsync -az --delete --stats "${link[@]}" -e "ssh ${ssh_opts[*]} -p ${ports[$i]}" \
    "$rel_dir/" "${logins[$i]}:${dirs[$i]}/rsync/$rel_name/")"
  local sent recv
  sent="$(awk -F': ' '/^Total bytes sent/ {gsub(/[,.]/, "", $2); print $2}' <<< "$s")"
  recv="$(awk -F': ' '/^Total bytes received/ {gsub(/[,.]/, "", $2); print $2}' <<< "$s")"
  echo "$(python3 -c "print(f'{$(now) - $t0:.3f}')") $((sent + recv)) 0 0"
}
sync_args() { # sync_args HOST_INDEX: the websnap sync command for a host
  local src=("$pull" main)
  [[ "$pull" == http://* || "$pull" == https://* ]] && src=("$pull/refs/main.snap.json")
  printf '%s\n' "$remote_websnap" --json sync "${src[@]}" --root "${dirs[$1]}/$strategy" "${pull_flags[@]}"
}
step_sync() {
  local i=$1 t0 j args peers=()
  mapfile -t args < <(sync_args "$i")
  [[ "$strategy" == share ]] && peers=(--peer "http://${lans[0]}:$share_port")
  t0="$(now)"
  j="$(on "$i" "${args[@]}" "${peers[@]}")"
  local fetched origin peer
  fetched=$(($(json_field fetched.payload_bytes <<< "$j") + $(json_field fetched.manifest_bytes <<< "$j")))
  if ((${#peers[@]})); then
    origin="$(json_field origin_bytes <<< "$j")" peer="$(json_field peer_bytes <<< "$j")"
  else
    origin=$fetched peer=0
  fi
  echo "$(python3 -c "print(f'{$(now) - $t0:.3f}')") 0 $origin $peer"
}
step_sync_others() { # the share strategy: the first host is already done
  if (($1 == 0)); then echo "0 0 0 0"; else step_sync "$1"; fi
}

# The mesh strategy: a group CA and credentials made here for this run, a
# `websnap mesh serve` on each host for its duration, and a fleet file.
mesh_start() {
  local i d
  rm -rf "$work/ca" "$work/creds"
  "$websnap" -q mesh ca --group fleet --dir "$work/ca"
  "$websnap" -q mesh issue deployer --ca "$work/ca" --output "$work/creds/deployer"
  {
    printf '[fleet]\nname = "fleet"\n\n[distribution]\nseeds = %s\n\n' "$mesh_seeds"
    printf '[origin]\nname = "deployer"\naddress = "%s"\n' "$mesh_origin"
  } > "$work/fleet.toml"
  for ((i = 0; i < n; i++)); do
    d="${dirs[$i]}"
    "$websnap" -q mesh issue "h$i" --ca "$work/ca" --output "$work/creds/h$i"
    on "$i" mkdir -p "$d/mesh-creds"
    rsync -a -e "ssh ${ssh_opts[*]} -p ${ports[$i]}" "$work/creds/h$i/" "${logins[$i]}:$d/mesh-creds/"
    on_sh "$i" "nohup $(printf '%q ' "$remote_websnap" mesh serve --group fleet --name "h$i" \
      --listen "${lans[$i]}:$((mesh_port + i))" --credentials "$d/mesh-creds" --root "$d/mesh") \
      > $(printf '%q' "$d/mesh.log") 2>&1 & echo \$! > $(printf '%q' "$d/mesh.pid")"
    printf '\n[[nodes]]\nname = "h%s"\naddress = "%s:%s"\nssh = "%s:%s"\nroot = "%s"\ncredentials = "%s"\n' \
      "$i" "${lans[$i]}" "$((mesh_port + i))" "${logins[$i]}" "${ports[$i]}" "$d/mesh" "$d/mesh-creds" >> "$work/fleet.toml"
  done
  mesh_running=1
  sleep 1
}
mesh_stop() {
  local i
  mesh_running=0
  for ((i = 0; i < n; i++)); do
    on_sh "$i" "kill \$(cat $(printf '%q' "${dirs[$i]}/mesh.pid")) 2>/dev/null || true"
  done
}
# Distributes the release; writes each host's results and prints the wall time.
step_mesh() {
  local t0 j
  t0="$(now)"
  j="$(WEBSNAP_SSH="ssh ${ssh_opts[*]}" WEBSNAP_REMOTE_COMMAND="$remote_websnap" "$websnap" --store "$store" --json \
    distribute "$rel_name" --fleet "$work/fleet.toml" --credentials "$work/creds/deployer" --listen "$mesh_listen")"
  python3 -c "print(f'{$(now) - $t0:.3f}')"
  python3 -c '
import json, sys
r = json.loads([l for l in sys.argv[2].splitlines() if l.startswith("{")][-1])
for i, h in enumerate(r["node_results"]):
    secs, origin, peer = h["elapsed_ms"] / 1000, h["origin_bytes"], h["peer_bytes"]
    open(f"{sys.argv[1]}/h.{i}", "w").write(f"{secs:.3f} {origin} 0 {peer}\n")
' "$work" "$j"
}

check() { # every host has the release
  local i got
  for ((i = 0; i < n; i++)); do
    if [[ "$strategy" == rsync ]]; then
      got="$(on_sh "$i" "sh -c $(printf '%q' "$remote_digest") - $(printf '%q' "${dirs[$i]}/rsync/$rel_name")")"
      [[ "$got" == "$rel_digest" ]] || { echo "${targets[$i]}: rsync tree differs from $rel_name" >&2; exit 1; }
    else
      got="$(on "$i" "$remote_websnap" --json current --root "${dirs[$i]}/$strategy" | json_field snapshot)"
      [[ "$got" == "$rel_id" ]] || { echo "${targets[$i]}: $strategy has $got, not $rel_id" >&2; exit 1; }
    fi
  done
}

summarize_hosts() { # prints the JSON fields for the per-host results
  python3 - "$n" "$work" << 'EOF'
import json, sys
n, work = int(sys.argv[1]), sys.argv[2]
rows = [list(map(float, open(f"{work}/h.{i}").read().split())) for i in range(n)]
secs = sorted(r[0] for r in rows)
print(json.dumps({
    "host_seconds_median": secs[len(secs) // 2], "host_seconds_max": secs[-1],
    "deployer_bytes": int(sum(r[1] for r in rows)), "bucket_bytes": int(sum(r[2] for r in rows)),
    "peer_bytes": int(sum(r[3] for r in rows)),
})[1:-1])
EOF
}

: > "$out"
for ((rep = 1; rep <= reps; rep++)); do
  for strategy in "${strategies[@]}"; do
    for ((i = 0; i < n; i++)); do
      on "$i" rm -rf "${dirs[$i]}/$strategy"
      if [[ "$strategy" == rsync ]]; then on "$i" mkdir -p "${dirs[$i]}/rsync"; fi
    done
    [[ "$strategy" == mesh ]] && mesh_start
    for rel_name in r1 r2; do
      if [[ "$rel_name" == r1 ]]; then rel_dir=$rel1 rel_id=$id1 rel_digest=$dig1; else rel_dir=$rel2 rel_id=$id2 rel_digest=$dig2; fi
      extra="" publish_s=0 seed_s=0
      case "$strategy" in
        push) wall="$(fan_out step_push)" ;;
        rsync) wall="$(fan_out step_rsync)" ;;
        bucket | share)
          t0="$(now)"
          "$websnap" --store "$store" -q push "$rel_name" "$publish" --name main
          publish_s="$(python3 -c "print(f'{$(now) - $t0:.3f}')")"
          if [[ "$strategy" == bucket ]]; then
            wall="$(fan_out step_sync)"
          else
            # The first host syncs from the bucket, then shares its store.
            t0="$(now)"
            step_sync 0 > "$work/seed"
            seed_s="$(python3 -c "print(f'{$(now) - $t0:.3f}')")"
            share_running=1
            on_sh 0 "nohup $(printf '%q ' "$remote_websnap" share --root "${dirs[0]}/share" --listen "${lans[0]}:$share_port") > $(printf '%q' "${dirs[0]}/share.log") 2>&1 & echo \$! > $(printf '%q' "${dirs[0]}/share.pid")"
            sleep 1
            wall="$(fan_out step_sync_others)"
            cp "$work/seed" "$work/h.0"
            share_stop
          fi
          wall="$(python3 -c "print(f'{$publish_s + $seed_s + $wall:.3f}')")"
          extra=",\"publish_seconds\":$publish_s,\"seed_seconds\":$seed_s"
          ;;
        mesh) wall="$(step_mesh)" ;;
        *) echo "unknown strategy $strategy" >&2; exit 2 ;;
      esac
      check
      line="{\"rep\":$rep,\"strategy\":\"$strategy\",\"release\":\"$rel_name\",\"hosts\":$n,\"seconds\":$wall$extra,$(summarize_hosts)}"
      record "$line"
      echo "$line"
    done
    [[ "$strategy" == mesh ]] && mesh_stop
  done
done

python3 - "$out" << 'EOF'
import json, sys, statistics
rows = [json.loads(l) for l in open(sys.argv[1])]
def human(b):
    return f"{b/1048576:.1f} MiB" if b >= 10 << 20 else f"{b/1024:.1f} KiB" if b >= 10240 else f"{b} B"
print("\n| Strategy | Release | Hosts | All live (median s) | Range (s) | Slowest host (s) | From this machine | From the bucket | Between hosts |")
print("|---|---|---:|---:|---:|---:|---:|---:|---:|")
for s in dict.fromkeys(r["strategy"] for r in rows):
    for rel in ("r1", "r2"):
        g = [r for r in rows if r["strategy"] == s and r["release"] == rel]
        if not g:
            continue
        t = sorted(r["seconds"] for r in g)
        med = lambda k: statistics.median(r[k] for r in g)
        print(f"| {s} | {'first deploy' if rel == 'r1' else 'next release'} | {g[0]['hosts']} | {statistics.median(t):.2f} "
              f"| {t[0]:.2f}–{t[-1]:.2f} | {med('host_seconds_max'):.2f} | {human(int(med('deployer_bytes')))} "
              f"| {human(int(med('bucket_bytes')))} | {human(int(med('peer_bytes')))} |")
EOF
