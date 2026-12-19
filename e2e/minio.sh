#!/usr/bin/env bash
# End-to-end test of publishing to and pulling from MinIO, a real
# S3-compatible server that, unlike moto, checks every request's signature.
#
# Needs: websnap on PATH (or WEBSNAP), the minio server binary (MINIO), and
# python3 with boto3 (PYTHON) to create the bucket.
#
#   MINIO=bin/minio PYTHON=venv/bin/python e2e/minio.sh
set -euo pipefail

websnap="${WEBSNAP:-websnap}"
minio="${MINIO:-minio}"
python="${PYTHON:-python3}"
work="$(mktemp -d)"
pid=""
cleanup() {
  [[ -z "$pid" ]] || { kill "$pid" 2> /dev/null || true; wait "$pid" 2> /dev/null || true; }
  rm -rf -- "$work"
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*"; exit 1; }
free_port() { "$python" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }

port="$(free_port)"
export MINIO_ROOT_USER=websnap-ci MINIO_ROOT_PASSWORD=websnap-ci-secret
"$minio" server --quiet --address "127.0.0.1:$port" "$work/data" > "$work/minio.log" 2>&1 &
pid=$!
export AWS_ENDPOINT_URL="http://127.0.0.1:$port"
for _ in $(seq 100); do
  curl -fsS -o /dev/null "$AWS_ENDPOINT_URL/minio/health/ready" 2> /dev/null && break
  sleep 0.2
done
curl -fsS -o /dev/null "$AWS_ENDPOINT_URL/minio/health/ready" || { cat "$work/minio.log"; fail "minio did not start"; }
"$minio" --version | head -1

export AWS_ACCESS_KEY_ID="$MINIO_ROOT_USER" AWS_SECRET_ACCESS_KEY="$MINIO_ROOT_PASSWORD" AWS_REGION=us-east-1
"$python" -c '
import boto3, os
boto3.client("s3", endpoint_url=os.environ["AWS_ENDPOINT_URL"]).create_bucket(Bucket="releases")'

mkdir -p "$work/app/assets"
echo '<h1>v1</h1>' > "$work/app/index.html"
head -c 4000000 /dev/urandom > "$work/app/assets/bundle.bin"
publisher=(env WEBSNAP_STORE="$work/publisher" "$websnap")
reader=(env WEBSNAP_STORE="$work/reader" "$websnap")
"$websnap" key generate -q -o "$work/release.key"
public="$("$websnap" --json key public "$work/release.key" | grep -o 'ed25519:[0-9a-f]*')"
payload() { grep -o '"payload_bytes":[0-9]*' | cut -d: -f2; }
objects() { grep -o '"objects_sent":[0-9]*' | cut -d: -f2; }
dest=s3://releases/shop

step "publish"
"${publisher[@]}" pack -q "$work/app" --name production --sign "$work/release.key"
first="$("${publisher[@]}" --json push production "$dest" --allow-http)"
[[ "$(objects <<< "$first")" -ge 2 ]] || fail "first publish sent $(objects <<< "$first") objects"
echo "first publish: $(objects <<< "$first") objects, $(payload <<< "$first") bytes"

step "pull into an empty store with the signature required"
"${reader[@]}" pull -q "$dest" production --allow-http --trusted-key "$public" --require-signature
"${reader[@]}" restore production --output "$work/out" -q
cmp "$work/app/assets/bundle.bin" "$work/out/assets/bundle.bin"

step "a one-file change moves one object each way"
echo '<h1>v2</h1>' > "$work/app/index.html"
"${publisher[@]}" pack -q "$work/app" --name production --sign "$work/release.key"
second="$("${publisher[@]}" --json push production "$dest" --allow-http)"
[[ "$(objects <<< "$second")" == 1 ]] || fail "second publish sent $(objects <<< "$second") objects"
pulled="$("${reader[@]}" --json pull "$dest" production --allow-http --trusted-key "$public")"
[[ "$(objects <<< "$pulled")" == 1 ]] || fail "second pull fetched $(objects <<< "$pulled") objects"
echo "second publish: $(payload <<< "$second") bytes up; pull: $(payload <<< "$pulled") bytes down"

step "sync keeps a release root at the reference"
root="$work/site"
synced="$("$websnap" --json sync "$dest" production --root "$root" --allow-http --trusted-key "$public" --require-signature)"
grep -q '"changed":true' <<< "$synced" || fail "first sync did not activate: $synced"
grep -q v2 "$root/current/index.html"
again="$("$websnap" --json sync "$dest" production --root "$root" --allow-http --trusted-key "$public" --require-signature)"
grep -q '"changed":false' <<< "$again" || fail "an unchanged reference was synced again: $again"

step "a wrong secret is an authentication error, and the secret is not printed"
set +e
AWS_SECRET_ACCESS_KEY=not-the-secret "${publisher[@]}" push production s3://releases/other --allow-http 2> "$work/auth.log"
code=$?
set -e
[[ "$code" == 6 ]] || { cat "$work/auth.log"; fail "expected exit code 6, got $code"; }
grep -q -e not-the-secret -e "$MINIO_ROOT_PASSWORD" "$work/auth.log" && fail "a secret appeared in an error message"
echo "refused: $(head -1 "$work/auth.log")"

step "a missing bucket is reported, not created"
set +e
"${publisher[@]}" push production s3://no-such-bucket/shop --allow-http 2> "$work/missing.log"
code=$?
set -e
[[ "$code" == 4 ]] || { cat "$work/missing.log"; fail "expected exit code 4 (not found), got $code"; }
grep -q 'does not exist' "$work/missing.log" || { cat "$work/missing.log"; fail "wrong error"; }
set +e
env WEBSNAP_STORE="$work/stranger" "$websnap" pull s3://no-such-bucket/shop production --allow-http 2> "$work/missing-pull.log"
code=$?
set -e
if [[ "$code" != 4 ]] || ! grep -q 'does not exist' "$work/missing-pull.log"; then
  cat "$work/missing-pull.log"; fail "a pull from a missing bucket gave exit code $code"
fi
echo "refused: $(head -1 "$work/missing.log")"

echo; echo "MinIO end-to-end test passed"
