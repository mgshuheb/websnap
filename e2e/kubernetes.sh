#!/usr/bin/env bash
# End-to-end test of the Helm chart on a kind cluster: an S3 bucket (moto)
# runs in the cluster, releases are published to it from the host, and the
# chart's pods fetch, verify and switch to them.
#
# Needs: docker, kind, kubectl, helm, curl and websnap on PATH (or WEBSNAP).
# Images default to the ones the chart and CI use; override them to test
# local builds:
#
#   WEBSNAP_IMAGE=websnap:e2e   built from this checkout if missing
#   APP_IMAGE=nginxinc/nginx-unprivileged:1.29-alpine
#   MOTO_IMAGE=motoserver/moto:5.1.14
#
# Set KEEP_CLUSTER=1 to leave the cluster running for inspection.
set -euo pipefail

websnap="${WEBSNAP:-websnap}"
cluster="${CLUSTER:-websnap-e2e}"
websnap_image="${WEBSNAP_IMAGE:-websnap:e2e}"
app_image="${APP_IMAGE:-nginxinc/nginx-unprivileged:1.29-alpine}"
moto_image="${MOTO_IMAGE:-motoserver/moto:5.1.14}"
here="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
pids=()
kc=(kubectl --context "kind-$cluster")
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2> /dev/null || true; done
  for p in "${pids[@]}"; do wait "$p" 2> /dev/null || true; done
  if [[ "${KEEP_CLUSTER:-}" != 1 ]]; then kind delete cluster --name "$cluster" > /dev/null 2>&1 || true; fi
  rm -rf -- "$work"
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
fail() {
  echo "FAIL: $*"
  "${kc[@]}" get pods -o wide || true
  "${kc[@]}" logs deployment/s3 --tail 20 || true
  for p in $("${kc[@]}" get pods -l app.kubernetes.io/name=websnap -o name 2> /dev/null); do
    "${kc[@]}" describe "$p" | sed -n '/^Init Containers:/,/^Conditions:/p' || true
    for c in websnap-init app websnap-follow; do
      echo "--- $p $c"
      "${kc[@]}" logs "$p" -c "$c" --tail 30 2>&1 || true
      "${kc[@]}" logs "$p" -c "$c" --previous --tail 30 2> /dev/null || true
    done
  done
  exit 1
}

# Prints the local port of a `kubectl port-forward` once it is listening.
forward() {
  local log="$work/forward-$1.log"
  "${kc[@]}" port-forward "svc/$1" ":$2" > "$log" 2>&1 & pids+=($!)
  for _ in $(seq 100); do
    local port
    port="$(sed -n 's/^Forwarding from 127\.0\.0\.1:\([0-9]*\) .*/\1/p' "$log" | head -1)"
    if [[ -n "$port" ]]; then echo "$port"; return 0; fi
    sleep 0.1
  done
  cat "$log"
  return 1
}

# The release each app container serves, one line per pod.
served() {
  for p in $("${kc[@]}" get pods -l app.kubernetes.io/name=websnap --field-selector=status.phase=Running -o name); do
    "${kc[@]}" exec "$p" -c app -- cat /srv/app/current/index.html
  done
}

# Waits until every pod serves $1.
wait_served() {
  for _ in $(seq 60); do
    local s
    s="$(served 2> /dev/null | sort -u)"
    [[ "$s" == "$1" ]] && return 0
    sleep 1
  done
  return 1
}

step "cluster and images"
if [[ -z "$(docker images -q "$websnap_image")" ]]; then
  docker build -t "$websnap_image" "$here"
fi
for i in "$app_image" "$moto_image"; do
  [[ -n "$(docker images -q "$i")" ]] || docker pull -q "$i"
done
kind create cluster --name "$cluster" --wait 120s
for i in "$websnap_image" "$app_image" "$moto_image"; do kind load docker-image --name "$cluster" "$i"; done

step "object storage in the cluster"
# Not named "moto", and without service links: Kubernetes would set
# MOTO_PORT=tcp://... in the pod, which moto reads as its own port.
# kubectl port-forward exits on its first failed connection, so the
# rollout waits for moto to accept connections before forwarding.
"${kc[@]}" apply -f - << MANIFEST
apiVersion: apps/v1
kind: Deployment
metadata:
  name: s3
spec:
  selector:
    matchLabels: {app: s3}
  template:
    metadata:
      labels: {app: s3}
    spec:
      enableServiceLinks: false
      containers:
        - name: moto
          image: $moto_image
          imagePullPolicy: Never
          ports: [{containerPort: 5000}]
          readinessProbe:
            tcpSocket: {port: 5000}
            periodSeconds: 1
---
apiVersion: v1
kind: Service
metadata:
  name: s3
spec:
  selector: {app: s3}
  ports: [{port: 5000}]
MANIFEST
"${kc[@]}" rollout status deployment/s3 --timeout 120s
s3_port="$(forward s3 5000)"
export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_REGION=us-east-1
export AWS_ENDPOINT_URL="http://127.0.0.1:$s3_port"
curl -fsS --retry 5 --retry-connrefused -X PUT "$AWS_ENDPOINT_URL/releases" > /dev/null || fail "the S3 endpoint did not answer"

step "publish a signed release"
mkdir -p "$work/site/assets"
echo v1 > "$work/site/index.html"
head -c 3000000 /dev/urandom > "$work/site/assets/bundle.bin"
publish=(env WEBSNAP_STORE="$work/publisher" "$websnap")
"$websnap" key generate -q -o "$work/release.key"
public="$("$websnap" --json key public "$work/release.key" | grep -o 'ed25519:[0-9a-f]*')"
"${publish[@]}" pack -q "$work/site" --name production --sign "$work/release.key"
"${publish[@]}" push -q production s3://releases/site --allow-http

step "install the chart"
# Moto accepts any credentials; real deployments name a Secret holding
# read-only keys.
"${kc[@]}" create secret generic bucket-credentials \
  --from-literal=AWS_ACCESS_KEY_ID=test --from-literal=AWS_SECRET_ACCESS_KEY=test
helm install site "$here/charts/websnap" --kube-context "kind-$cluster" --wait --timeout 180s \
  --set source.location=s3://releases/site \
  --set source.ref=production \
  --set source.credentialsSecret=bucket-credentials \
  --set source.env.AWS_ENDPOINT_URL=http://s3:5000 \
  --set source.env.AWS_REGION=us-east-1 \
  --set source.allowHttp=true \
  --set "trust.keys[0]=$public" \
  --set follow.interval=2s \
  --set websnap.image.repository="${websnap_image%:*}" \
  --set websnap.image.tag="${websnap_image##*:}" \
  --set websnap.image.pullPolicy=Never \
  --set app.image.repository="${app_image%:*}" \
  --set app.image.tag="${app_image##*:}" \
  --set app.image.pullPolicy=Never || fail "helm install"
[[ "$(served)" == $'v1\nv1' ]] || fail "pods do not serve v1: $(served)"
web_port="$(forward site-websnap 80)"
[[ "$(curl -fsS "http://127.0.0.1:$web_port/")" == v1 ]] || fail "service does not serve v1"
[[ "$(curl -fsS "http://127.0.0.1:$web_port/assets/bundle.bin" | wc -c)" == 3000000 ]] || fail "asset missing"

step "a new release reaches every pod without a restart"
echo v2 > "$work/site/index.html"
"${publish[@]}" pack -q "$work/site" --name production --sign "$work/release.key"
"${publish[@]}" push -q production s3://releases/site --allow-http
wait_served v2 || fail "pods did not switch to v2: $(served)"
[[ "$(curl -fsS "http://127.0.0.1:$web_port/")" == v2 ]] || fail "service does not serve v2"
restarts="$("${kc[@]}" get pods -l app.kubernetes.io/name=websnap -o jsonpath='{range .items[*]}{range .status.containerStatuses[*]}{.restartCount}{"\n"}{end}{end}' | sort -u)"
[[ "$restarts" == 0 ]] || fail "containers restarted: $restarts"
for p in $("${kc[@]}" get pods -l app.kubernetes.io/name=websnap -o name); do
  # The 3 MB asset is reused; only the changed page is fetched.
  "${kc[@]}" logs "$p" -c websnap-follow | grep -q 'Fetched: *3 B in 1 objects' || fail "$p fetched more than the change"
done

step "an unsigned release is refused and v2 keeps serving"
echo v3 > "$work/site/index.html"
"${publish[@]}" pack -q "$work/site" --name production
"${publish[@]}" push -q production s3://releases/site --allow-http
sleep 6
[[ "$(served | sort -u)" == v2 ]] || fail "an unsigned release was activated: $(served)"
for p in $("${kc[@]}" get pods -l app.kubernetes.io/name=websnap -o name); do
  "${kc[@]}" logs "$p" -c websnap-follow | grep -qi 'not signed by a trusted key\|signature' || fail "$p did not report the refusal"
done

step "the next signed release is picked up"
echo v4 > "$work/site/index.html"
"${publish[@]}" pack -q "$work/site" --name production --sign "$work/release.key"
"${publish[@]}" push -q production s3://releases/site --allow-http
wait_served v4 || fail "pods did not switch to v4: $(served)"

step "pods stop promptly"
start="$(date +%s)"
"${kc[@]}" delete pod -l app.kubernetes.io/name=websnap --wait=true --timeout 60s > /dev/null
elapsed=$(($(date +%s) - start))
((elapsed < 20)) || fail "pods took ${elapsed}s to stop"
"${kc[@]}" rollout status deployment/site-websnap --timeout 120s
wait_served v4 || fail "replacement pods do not serve v4: $(served)"

echo
echo "kubernetes end-to-end: all checks passed"
