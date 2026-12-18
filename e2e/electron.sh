#!/usr/bin/env bash
# End-to-end test of @websnap/electron inside a real Electron runtime: the
# example app in examples/desktop/electron is started repeatedly (under Xvfb
# when there is no display) against a file:// bucket that a publisher writes
# signed releases to. Each start reports which content the window rendered
# and what the update did, and the script checks the sequence: shipped
# content, then each published release after one restart, refusal of a
# release signed with another key, and rollback.
#
# Needs: node and npm, @websnap/core built (npm run build -w @websnap/core),
# xvfb-run when DISPLAY is unset.
#
#   e2e/electron.sh
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
app="$repo/examples/desktop/electron"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*"; exit 1; }

step "install the example app and the Electron binary"
(cd "$app" && npm ci --no-audit --no-fund)
# npm may skip dependency install scripts; fetch the binary explicitly.
[[ -f "$app/node_modules/electron/path.txt" ]] || node "$app/node_modules/electron/install.js"
electron="$(cd "$app" && node -p 'require("electron")')"
[[ -x "$electron" ]] || fail "no Electron binary at $electron"

# The publisher: a store, the release key, a rogue key and a file:// bucket.
publish() {
  local title="$1" key="$2"
  # shellcheck disable=SC2016 # JavaScript, not shell
  node -e '
    const ws = require("@websnap/core"), fs = require("fs"), path = require("path")
    const [work, title, key] = process.argv.slice(1)
    const src = path.join(work, "src")
    fs.rmSync(src, { recursive: true, force: true })
    fs.mkdirSync(src)
    fs.copyFileSync(path.join(process.env.APP, "bundled", "app.js"), path.join(src, "app.js"))
    const html = fs.readFileSync(path.join(process.env.APP, "bundled", "index.html"), "utf8")
    fs.writeFileSync(path.join(src, "index.html"), html.replace(">bundled<", `>${title}<`))
    const opts = { store: path.join(work, "publisher"), signingKey: key }
    ws.pack(src, opts)
      .then((p) => ws.push(p.snapshot, require("url").pathToFileURL(path.join(work, "bucket")).href, { ...opts, name: "stable" }))
      .then((r) => console.log(`published ${title}`))
      .catch((e) => { console.error(e.message); process.exit(1) })
  ' "$work" "$title" "$key"
}
export APP="$app" NODE_PATH="$repo/node_modules"
key="$(node -e 'require("@websnap/core").generateKey(process.argv[1]).then((k) => console.log(k.publicKey))' "$work/release.key")"
node -e 'require("@websnap/core").generateKey(process.argv[1])' "$work/rogue.key"

# Starts the app once and prints its report.
n=0
run() {
  n=$((n + 1))
  local report="$work/run$n.json"
  local cmd=("$electron" --no-sandbox --disable-gpu --disable-component-update "--user-data-dir=$work/userdata" "$app")
  if [[ -z "${DISPLAY:-}" ]]; then cmd=(xvfb-run -a "${cmd[@]}"); fi
  WEBSNAP_CHANNEL="$(node -p 'require("url").pathToFileURL(process.argv[1]).href' "$work/bucket")" \
    WEBSNAP_TRUSTED_KEY="$key" WEBSNAP_REPORT="$report" WEBSNAP_ROLLBACK="${ROLLBACK:-}" \
    timeout 120 "${cmd[@]}" > "$work/run$n.log" 2>&1 || { cat "$work/run$n.log"; fail "app run $n failed"; }
  [[ -f "$report" ]] || { cat "$work/run$n.log"; fail "app run $n wrote no report"; }
  cat "$report"
}
# field <run> <js expression over r>
field() { node -p "const r = require('$work/run$1.json'); $2"; }
expect() { [[ "$(field "$1" "$2")" == "$3" ]] || fail "run $1: $2 is $(field "$1" "$2"), expected $3"; }

step "first start: shipped content, then install v1"
publish v1 "$work/release.key"
run
expect 1 "r.shown.version" bundled
expect 1 "r.shown.script" loaded
expect 1 "r.update.changed && r.update.restartRequired" true
expect 1 "r.update.fetchedBytes > 0" true

step "second start: v1 served from the release, nothing new"
run
expect 2 "r.shown.version" v1
expect 2 "r.shown.script" loaded
expect 2 "r.dir.startsWith('$work/userdata/updates/')" true
expect 2 "r.update.changed" false

step "v2 published: installed while v1 is served, shown after a restart"
publish v2 "$work/release.key"
run
expect 3 "r.shown.version" v1
expect 3 "r.update.changed && r.update.restartRequired" true
run
expect 4 "r.shown.version" v2

step "a release signed with another key is refused"
publish v3-rogue "$work/rogue.key"
run
expect 5 "r.shown.version" v2
expect 5 "typeof r.error" string
echo "refused: $(field 5 r.error)"
run
expect 6 "r.shown.version" v2

step "rollback to v1"
ROLLBACK=1 run
expect 7 "r.shown.version" v2
ROLLBACK='' run
expect 8 "r.shown.version" v1

printf '\nElectron app followed signed releases in a real Electron runtime.\n'
