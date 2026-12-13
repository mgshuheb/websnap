#!/usr/bin/env bash
# A local dry run of benchmarks/fleet.sh: N "hosts" that are directories
# behind one local sshd, reached through an emulated shared uplink, with the
# bucket served over HTTP through its own emulated link. It checks the
# harness end to end; its numbers depend on the emulated links chosen here
# and say nothing about real networks.
#
# Usage: benchmarks/fleet-local.sh RELEASE1 RELEASE2
# Environment: HOSTS (8), UPLINK_RTT_MS (40), UPLINK_MBPS (100, shared by
# all hosts), BUCKET_RTT_MS (20), BUCKET_MBPS (1000, shared), SSH_PORT
# (2222), MESH_PORT (18418), REPS (1), STRATEGIES, OUT. Starts sshd as root (with sudo when not
# root) for the current user.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
rel1="$(cd "${1:?usage: benchmarks/fleet-local.sh RELEASE1 RELEASE2}" && pwd)"
rel2="$(cd "${2:?usage: benchmarks/fleet-local.sh RELEASE1 RELEASE2}" && pwd)"
websnap="${WEBSNAP_BIN:-$repo/target/release/websnap}"
bench="${WEBSNAP_BENCH_BIN:-$repo/target/release/websnap-bench}"
hosts="${HOSTS:-8}" ssh_port="${SSH_PORT:-2222}"
work="$(mktemp -d)"
sudo=""
[[ "$(id -u)" == 0 ]] || sudo="sudo"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2> /dev/null || true; done
  if [[ -f "$work/sshd.pid" ]]; then $sudo kill "$(cat "$work/sshd.pid")" 2> /dev/null || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

ssh-keygen -q -t ed25519 -N '' -f "$work/host_key"
ssh-keygen -q -t ed25519 -N '' -f "$work/key"
cp "$work/key.pub" "$work/authorized_keys"
chmod 600 "$work/authorized_keys"
cat > "$work/sshd_config" << CONF
Port $ssh_port
ListenAddress 127.0.0.1
HostKey $work/host_key
PidFile $work/sshd.pid
AuthorizedKeysFile $work/authorized_keys
AuthenticationMethods publickey
PasswordAuthentication no
PermitRootLogin prohibit-password
StrictModes no
UsePAM ${SSHD_USE_PAM:-no}
MaxStartups 100:30:200
MaxSessions 100
SetEnv PATH=$(dirname "$websnap"):/usr/local/bin:/usr/bin:/bin
CONF
$sudo mkdir -p /run/sshd
$sudo /usr/sbin/sshd -f "$work/sshd_config" -E "$work/sshd.log"
for _ in $(seq 50); do [[ -s "$work/sshd.pid" ]] && break; sleep 0.1; done

port_of() { # port_of LOG: waits for the emulator's "listening on" line
  for _ in $(seq 100); do
    if grep -q 'listening on' "$1" 2> /dev/null; then sed -n 's/.*:\([0-9]*\)$/\1/p' "$1" | head -1; return; fi
    sleep 0.1
  done
  echo "link emulator did not start" >&2
  exit 1
}
"$bench" netem --target "127.0.0.1:$ssh_port" --rtt-ms "${UPLINK_RTT_MS:-40}" --mbps "${UPLINK_MBPS:-100}" --shared \
  > "$work/uplink.log" &
pids+=($!)
uplink="$(port_of "$work/uplink.log")"

mkdir -p "$work/bucket"
# A static file server with keep-alive and a listen backlog that a fleet's
# parallel requests do not overflow (http.server's default backlog is 5).
python3 -I -c '
import functools, http.server, sys
class Server(http.server.ThreadingHTTPServer):
    request_queue_size = 1024
class Handler(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args):
        pass
handler = functools.partial(Handler, directory=sys.argv[1])
with Server(("127.0.0.1", 0), handler) as server:
    print("Serving HTTP on port", server.server_address[1], flush=True)
    server.serve_forever()
' "$work/bucket" > "$work/http.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do grep -q 'Serving HTTP' "$work/http.log" && break; sleep 0.1; done
http_port="$(sed -n 's/.*port \([0-9]*\).*/\1/p' "$work/http.log" | head -1)"
"$bench" netem --target "127.0.0.1:$http_port" --rtt-ms "${BUCKET_RTT_MS:-20}" --mbps "${BUCKET_MBPS:-1000}" --shared \
  > "$work/bucketlink.log" &
pids+=($!)
bucket_port="$(port_of "$work/bucketlink.log")"

# The mesh strategy's origin (this machine) sits behind its own emulated
# uplink with the same settings as the SSH one; traffic between hosts is on
# loopback, as for share.
origin_port="$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
"$bench" netem --target "127.0.0.1:$origin_port" --rtt-ms "${UPLINK_RTT_MS:-40}" --mbps "${UPLINK_MBPS:-100}" --shared \
  > "$work/originlink.log" &
pids+=($!)
origin_link="$(port_of "$work/originlink.log")"

for ((i = 0; i < hosts; i++)); do
  echo "$(id -un)@127.0.0.1:$uplink 127.0.0.1 $work/hosts/h$i"
done > "$work/hosts.txt"

echo "dry run: $hosts hosts behind a shared ${UPLINK_MBPS:-100} Mbit/s, ${UPLINK_RTT_MS:-40} ms uplink;" \
  "bucket at ${BUCKET_RTT_MS:-20} ms, ${BUCKET_MBPS:-1000} Mbit/s shared; peers on loopback"
MESH_ORIGIN="127.0.0.1:$origin_link" MESH_LISTEN="127.0.0.1:$origin_port" MESH_PORT="${MESH_PORT:-18418}" \
  PUBLISH="file://$work/bucket" PULL="http://127.0.0.1:$bucket_port" PULL_FLAGS="--allow-http" \
  SSH_KEY="$work/key" REMOTE_WEBSNAP="$websnap" REPS="${REPS:-1}" \
  SSH_OPTS="-o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR" \
  "$repo/benchmarks/fleet.sh" "$work/hosts.txt" "$rel1" "$rel2"
