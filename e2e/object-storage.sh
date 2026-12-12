#!/usr/bin/env bash
# End-to-end test of publishing to and pulling from object storage, against
# moto's S3 server and Azurite (Azure Blob Storage), using the real wire
# protocols: presigned S3 requests and Azure shared access signatures.
#
# Needs: websnap on PATH (or WEBSNAP), python3 with moto[server], boto3 and
# azure-storage-blob (PYTHON), and Azurite (AZURITE, the azurite-blob command).
#
#   PYTHON=venv/bin/python AZURITE=node_modules/.bin/azurite-blob e2e/object-storage.sh
set -euo pipefail

websnap="${WEBSNAP:-websnap}"
python="${PYTHON:-python3}"
azurite="${AZURITE:-azurite-blob}"
work="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2> /dev/null || true; done
  # Let the servers exit before removing the files they write.
  for p in "${pids[@]}"; do wait "$p" 2> /dev/null || true; done
  rm -rf -- "$work"
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*"; exit 1; }
free_port() { "$python" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
wait_port() { for _ in $(seq 100); do (echo > "/dev/tcp/127.0.0.1/$1") 2> /dev/null && return 0; sleep 0.1; done; return 1; }

s3_port="$(free_port)"
az_port="$(free_port)"
"$python" -m moto.server -H 127.0.0.1 -p "$s3_port" > "$work/moto.log" 2>&1 & pids+=($!)
"$azurite" --silent --disableTelemetry --blobHost 127.0.0.1 --blobPort "$az_port" --location "$work/azurite" > "$work/azurite.log" 2>&1 & pids+=($!)
wait_port "$s3_port" || { cat "$work/moto.log"; fail "moto did not start"; }
wait_port "$az_port" || { cat "$work/azurite.log"; fail "azurite did not start"; }

export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_REGION=us-east-1
export AWS_ENDPOINT_URL="http://127.0.0.1:$s3_port"
"$python" -c '
import boto3, os
boto3.client("s3", endpoint_url=os.environ["AWS_ENDPOINT_URL"]).create_bucket(Bucket="releases")'

# Azurite's well-known development account; the SAS is created with it.
export AZURE_STORAGE_BLOB_ENDPOINT="http://127.0.0.1:$az_port/devstoreaccount1"
AZURE_STORAGE_SAS_TOKEN="$("$python" -c '
import datetime, os
from azure.storage.blob import BlobServiceClient, ContainerSasPermissions, generate_container_sas
account = "devstoreaccount1"
key = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=="
svc = BlobServiceClient(os.environ["AZURE_STORAGE_BLOB_ENDPOINT"], credential={"account_name": account, "account_key": key})
svc.create_container("releases")
print(generate_container_sas(account, "releases", account_key=key,
    permission=ContainerSasPermissions(read=True, write=True, create=True),
    expiry=datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(hours=1)))')"
export AZURE_STORAGE_SAS_TOKEN

mkdir -p "$work/app/assets"
echo '<h1>v1</h1>' > "$work/app/index.html"
head -c 4000000 /dev/urandom > "$work/app/assets/bundle.bin"
publisher=(env WEBSNAP_STORE="$work/publisher" "$websnap")
"$websnap" key generate -q -o "$work/release.key"
public="$("$websnap" --json key public "$work/release.key" | grep -o 'ed25519:[0-9a-f]*')"
"${publisher[@]}" pack -q "$work/app" --name production --sign "$work/release.key"

payload() { grep -o '"payload_bytes":[0-9]*' | cut -d: -f2; }
objects() { grep -o '"objects_sent":[0-9]*' | cut -d: -f2; }

for dest in "s3://releases/shop" "azure://devstoreaccount1/releases/shop"; do
  step "publish to $dest"
  first="$("${publisher[@]}" --json push production "$dest" --allow-http)"
  [[ "$(objects <<< "$first")" -ge 2 ]] || fail "first publish sent $(objects <<< "$first") objects"
  echo "first publish: $(objects <<< "$first") objects, $(payload <<< "$first") bytes"

  step "pull into an empty store with the signature required"
  reader=(env WEBSNAP_STORE="$work/reader-${dest%%:*}" "$websnap")
  "${reader[@]}" --json pull "$dest" production --allow-http --trusted-key "$public" > /dev/null
  "${reader[@]}" restore production --output "$work/out-${dest%%:*}" -q
  cmp "$work/app/assets/bundle.bin" "$work/out-${dest%%:*}/assets/bundle.bin"

  step "a one-file change moves one object each way"
  echo "<h1>v2 ${dest%%:*}</h1>" > "$work/app/index.html"
  "${publisher[@]}" pack -q "$work/app" --name production --sign "$work/release.key"
  second="$("${publisher[@]}" --json push production "$dest" --allow-http)"
  [[ "$(objects <<< "$second")" == 1 ]] || fail "second publish sent $(objects <<< "$second") objects"
  pulled="$("${reader[@]}" --json pull "$dest" production --allow-http --trusted-key "$public")"
  [[ "$(objects <<< "$pulled")" == 1 ]] || fail "second pull fetched $(objects <<< "$pulled") objects"
  echo "second publish: $(payload <<< "$second") bytes up; pull: $(payload <<< "$pulled") bytes down"
  "${reader[@]}" restore production --output "$work/out2-${dest%%:*}" -q
  grep -q "v2 ${dest%%:*}" "$work/out2-${dest%%:*}/index.html"

  step "an untrusted key is refused before anything is fetched"
  other="$("$websnap" --json key generate -o "$work/other-${dest%%:*}.key" | grep -o 'ed25519:[0-9a-f]*')"
  if env WEBSNAP_STORE="$work/stranger-${dest%%:*}" "$websnap" pull "$dest" production --allow-http \
      --trusted-key "$other" 2> "$work/untrusted.log"; then
    fail "pull with an untrusted key succeeded"
  fi
  grep -q 'not signed by a trusted key' "$work/untrusted.log" || { cat "$work/untrusted.log"; fail "wrong error"; }
  [[ ! -d "$work/stranger-${dest%%:*}/objects" ]] || [[ -z "$(find "$work/stranger-${dest%%:*}/objects" -type f)" ]] \
    || fail "objects were fetched before the trust check"
  echo "refused"
done

step "sync keeps a release root at the reference"
root="$work/site"
synced="$("$websnap" --json sync s3://releases/shop production --root "$root" --allow-http --trusted-key "$public" --require-signature)"
grep -q '"changed":true' <<< "$synced" || fail "first sync did not activate: $synced"
cmp "$work/app/assets/bundle.bin" "$root/current/assets/bundle.bin"
again="$("$websnap" --json sync s3://releases/shop production --root "$root" --allow-http --trusted-key "$public" --require-signature)"
grep -q '"changed":false' <<< "$again" || fail "an unchanged reference was synced again: $again"
echo "<h1>v3</h1>" > "$work/app/index.html"
"${publisher[@]}" pack -q "$work/app" --name production --sign "$work/release.key"
"${publisher[@]}" push -q production s3://releases/shop --allow-http
third="$("$websnap" --json sync s3://releases/shop production --root "$root" --allow-http --trusted-key "$public" --require-signature)"
[[ "$(objects <<< "$third")" == 1 ]] || fail "sync fetched $(objects <<< "$third") objects for a one-file change"
grep -q v3 "$root/current/index.html"
grep -q v2 "$root/previous/index.html"
echo "sync: $(payload <<< "$third") bytes for a one-file change"

step "plain http endpoints need an explicit opt-in"
if "${publisher[@]}" push production s3://releases/shop 2> "$work/insecure.log"; then
  fail "push to an http endpoint succeeded without --allow-http"
fi
grep -q 'requires https' "$work/insecure.log" || { cat "$work/insecure.log"; fail "wrong error"; }
echo "refused"

step "a forged signature is an authentication error"
# moto does not check S3 signatures; Azurite checks shared access signatures.
set +e
AZURE_STORAGE_SAS_TOKEN="${AZURE_STORAGE_SAS_TOKEN%%sig=*}sig=Zm9yZ2Vk" \
  "${publisher[@]}" push production azure://devstoreaccount1/releases/other --allow-http 2> "$work/auth.log"
code=$?
set -e
[[ "$code" == 6 ]] || { cat "$work/auth.log"; fail "expected exit code 6, got $code"; }
grep -q 'sig=' "$work/auth.log" && fail "the SAS token appeared in an error message"
echo "refused: $(head -1 "$work/auth.log")"

echo; echo "object storage end-to-end test passed"
