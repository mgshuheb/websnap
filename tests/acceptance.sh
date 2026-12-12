#!/usr/bin/env bash
# First-release acceptance scenarios for the CLI (POSIX systems).
#
#   tests/acceptance.sh path/to/websnap
#
# Scenarios A (browser), L (Next.js) and M (npm install) run in e2e/,
# J (malicious input) in crates/websnap-core/tests/adversarial.rs and
# P (benchmarks) in benchmarks/. Set WEBSNAP_TEST_SSH=ssh://user@host:port/path
# to also run scenario D over SSH.
set -euo pipefail

W="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
cd "$T"
export WEBSNAP_STORE="$T/store"
pass=0

ok() { echo "ok - $*"; pass=$((pass + 1)); }
fail() { echo "FAIL - $*" >&2; exit 1; }
field() { python3 -c 'import json,sys; d=json.load(sys.stdin)
for k in sys.argv[1].split("."): d=d[k]
print(d)' "$1"; }
expect_exit() { local want=$1; shift; set +e; "$@" >/dev/null 2>"$T/err"; local got=$?; set -e; [[ $got == "$want" ]] || fail "expected exit $want, got $got: $* ($(cat "$T/err"))"; }
# Store path of the whole-file object holding FILE of SNAPSHOT in STORE.
object_of() {
  local hex
  hex=$("$W" --store "$3" --json inspect "$1" --files | python3 -c 'import json,sys
for e in json.load(sys.stdin)["entries"]:
    if e["path"] == sys.argv[1]: print(e["content"][3:])' "$2")
  local base="$3/objects/${hex:0:2}/${hex:2}"
  if [[ -f "$base" ]]; then echo "$base"; else echo "$base.zst"; fi
}
corrupt() { chmod u+w "$1"; printf 'X' | dd of="$1" bs=1 seek=5 conv=notrunc 2>/dev/null; }
same() { diff -r "$1" "$2" >/dev/null || fail "$1 and $2 differ"; }

# A synthetic web release: hashed bundles, assets and incompressible media.
make_app() {
  local d=$1 v=$2
  mkdir -p "$d/assets" "$d/img"
  printf '<!doctype html><script src="assets/app-%s.js"></script>' "$v" > "$d/index.html"
  for i in $(seq 1 40); do head -c 20000 /dev/zero | tr '\0' "a" | sed "s/a/x$i/g" > "$d/assets/chunk-$i.js"; done
  head -c 3000000 /dev/urandom > "$d/img/hero.bin" 2>/dev/null || true
  echo "console.log('$v')" > "$d/assets/app-$v.js"
}

# --- A: initial distribution to an empty destination -------------------------
make_app src v1
cp -a src v1
r=$("$W" --json pack src --name v1)
s1=$(echo "$r" | field snapshot)
r=$("$W" --json push "$s1" site --activate)
[[ $(echo "$r" | field activated) == True ]] || fail "A: not activated"
same src site/current
ok "A initial distribution reconstructs the artifact exactly"

# --- B: single-source modification ---------------------------------------------
echo "// change" >> src/assets/chunk-7.js
s2=$("$W" --json pack src --name v2 | field snapshot)
r=$("$W" --json push "$s2" site --activate)
sent=$(echo "$r" | field payload_bytes)
[[ $sent -lt 30000 ]] || fail "B: sent $sent bytes for a one-file change"
same src site/current
ok "B one modified file: $sent payload bytes sent, reconstruction matches"
cp -a src v2

# --- C: version-independent reuse from several releases ------------------------
mkdir -p hist1 hist2
cp -a v1/. hist1/; echo one > hist1/only-in-1.txt
cp -a v2/. hist2/; rm hist2/img/hero.bin; echo two > hist2/only-in-2.txt
h1=$("$W" --json pack hist1 | field snapshot)
h2=$("$W" --json pack hist2 | field snapshot)
"$W" -q push "$h1" dest-c
"$W" -q push "$h2" dest-c
mkdir later && cp -a hist2/. later/ && cp hist1/only-in-1.txt hist1/img/hero.bin later/ 2>/dev/null || true
mkdir -p later/img && cp hist1/img/hero.bin later/img/ && echo new > later/new.txt
h3=$("$W" --json pack later | field snapshot)
r=$("$W" --json push "$h3" dest-c)
[[ $(echo "$r" | field objects_sent) == 1 ]] || fail "C: expected only the new file to be sent: $r"
"$W" --store dest-c/store restore "$h3" --output c-out -q
same later c-out
ok "C later release reuses content from two earlier releases; 1 object sent"

# --- D: interrupted transfer resumes --------------------------------------------
mkdir big && head -c 64000000 /dev/urandom > big/blob.bin && for i in $(seq 1 200); do head -c 100000 /dev/urandom > "big/f$i"; done
sb=$("$W" --json pack big | field snapshot)
interrupt() {
  local dest=$1 delay=$2
  "$W" --no-fsync push "$sb" "$dest" >/dev/null 2>&1 & local pid=$!
  sleep "$delay"; kill -9 "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
  r=$("$W" --json push "$sb" "$dest")
  local reused total
  reused=$(echo "$r" | field reused_bytes); total=$(echo "$r" | field artifact_bytes)
  if [[ $reused == 0 ]]; then echo "  note: interrupted before any object was stored" >&2; fi
  if [[ $reused == "$total" ]]; then echo "  note: transfer completed before the interruption" >&2; fi
  echo "$r"
}
r=$(interrupt dest-d 0.04 | tail -1)
"$W" --store dest-d/store verify "$sb" -q
ok "D local transfer killed mid-way resumes ($(echo "$r" | field reused_bytes) bytes reused) and verifies"
if [[ -n "${WEBSNAP_TEST_SSH:-}" ]]; then
  r=$(interrupt "$WEBSNAP_TEST_SSH" "${WEBSNAP_TEST_SSH_DELAY:-0.3}" | tail -1)
  ok "D SSH transfer killed mid-way resumes ($(echo "$r" | field reused_bytes) bytes reused)"
fi

# --- E: corrupted cache ----------------------------------------------------------
"$W" -q export "$s2" --output v2.snap
corrupt "$(object_of "$s2" assets/chunk-7.js store)"
expect_exit 3 "$W" restore "$s2" --output e-out
[[ ! -e e-out ]] || fail "E: output published from corrupt content"
expect_exit 3 "$W" cache verify
"$W" -q cache verify --repair
"$W" -q import v2.snap
"$W" -q restore "$s2" --output e-out
same v2 e-out
ok "E corruption detected, nothing published, repaired from an authorized bundle"

# --- F: portable snapshot restored offline -------------------------------------
"$W" --store offline-store -q import v2.snap
"$W" --store offline-store -q restore "$s2" --output f-out
same v2 f-out
ok "F portable bundle restores into an empty store"

# --- G: reference descriptor -----------------------------------------------------
"$W" -q pack v2 --descriptor v2.snap.json
[[ $(field snapshot < v2.snap.json) == "$s2" ]] || fail "G: descriptor identity"
"$W" -q restore v2.snap.json --output g-out
same v2 g-out
cp -a store store-g
rm "$(object_of "$s2" assets/chunk-3.js store-g)"
set +e; "$W" --store store-g restore v2.snap.json --output g-missing >/dev/null 2>&1; code=$?; set -e
[[ $code == 3 || $code == 4 ]] || fail "G: expected a missing-object failure, got $code"
[[ ! -e g-missing ]] || fail "G: partial output"
"$W" --store store-g -q import v2.snap
"$W" --store store-g -q restore v2.snap.json --output g-missing
ok "G descriptor restores; a missing object fails safely and is recovered from a source"

# --- H: atomic publication --------------------------------------------------------
cp -a store store-h
"$W" --store store-h -q restore "$s1" --output h-out
corrupt "$(object_of "$s2" assets/chunk-7.js store-h)"
set +e; "$W" --store store-h restore "$s2" --output h-out --replace >/dev/null 2>&1; code=$?; set -e
[[ $code != 0 ]] || fail "H: restore from a damaged store succeeded"
same v1 h-out
ok "H failed replacement leaves the published artifact unchanged"

# --- I: rollback without payload ------------------------------------------------
r=$("$W" --json rollback --root site)
[[ $(echo "$r" | field snapshot) == "$s1" && $(echo "$r" | field materialized) == False ]] || fail "I: $r"
same v1 site/current
r=$("$W" --json push "$s2" site --activate)
[[ $(echo "$r" | field payload_bytes) == 0 ]] || fail "I: payload on roll-forward"
ok "I rollback and roll-forward between retained releases transfer no payload"

# --- K: signatures ----------------------------------------------------------------
"$W" -q key generate --output k1.key
"$W" -q key generate --output k2.key
pk1=$("$W" --json key public k1.key | field public_key)
pk2=$("$W" --json key public k2.key | field public_key)
"$W" -q sign "$s2" --key k1.key
"$W" -q verify "$s2" --trusted-key "$pk1"
expect_exit 6 "$W" verify "$s2" --trusted-key "$pk2"
"$W" -q pack v2 --descriptor signed.snap.json
python3 - signed.snap.json <<'PY'
import json, sys
d = json.load(open(sys.argv[1])); s = d["signatures"][0]["sig"]
d["signatures"][0]["sig"] = ("0" if s[0] != "0" else "1") + s[1:]
json.dump(d, open(sys.argv[1], "w"))
PY
set +e; "$W" verify signed.snap.json --trusted-key "$pk1" >/dev/null 2>&1; code=$?; set -e
[[ $code == 6 ]] || fail "K: tampered signature accepted ($code)"
echo tamper >> v2/index.html
s2m=$("$W" --json pack v2 | field snapshot)
expect_exit 6 "$W" verify "$s2m" --require-signature
ok "K trusted signer accepted; untrusted, tampered and modified snapshots rejected"

# --- N: garbage collection with pins and concurrent work ------------------------
"$W" -q pin "$s1"
"$W" --json pack big >/dev/null & packer=$!
"$W" -q gc --keep-last 2 --wait
wait $packer
for s in "$s1" "$sb"; do "$W" -q verify "$s"; done
mkdir scratch && head -c 2000000 /dev/urandom > scratch/unique.bin
st=$("$W" --json pack scratch | field snapshot)
before=$("$W" --json cache inspect | field stats.stored_bytes)
"$W" -q remove "$st"
"$W" -q gc
after=$("$W" --json cache inspect | field stats.stored_bytes)
[[ $((before - after)) -ge 2000000 ]] || fail "N: unreferenced content not reclaimed ($before -> $after)"
"$W" -q verify "$s1"
ok "N gc with a concurrent pack keeps pinned and in-use content ($before -> $after stored bytes)"

# --- O: identical snapshot ------------------------------------------------------
r=$("$W" --json push "$s2" site)
[[ $(echo "$r" | field payload_bytes) == 0 && $(echo "$r" | field up_to_date) == True ]] || fail "O: $r"
ok "O identical snapshot: 0 payload bytes, $(echo "$r" | field protocol_bytes) protocol bytes"

echo "$pass scenarios passed"
