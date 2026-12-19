#!/usr/bin/env bash
# End-to-end test of the framework presets against real production builds:
# each project in examples/frameworks is installed and built with its own
# toolchain, in each of its output modes, packed and pushed with
# websnap-framework into a release root, activated, and then served from the
# activated release (server builds after running the install command the
# preset recorded) and fetched over HTTP.
#
# A target is FRAMEWORK or FRAMEWORK:MODE. A mode is built with the
# project's `build:MODE` script if it has one, else `npm run build` with
# WEBSNAP_EXAMPLE_MODE=MODE.
#
# Needs: node and npm, @websnap/core built (npm run build -w @websnap/core).
#
#   e2e/frameworks.sh [target ...]
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
cli="$repo/packages/frameworks/bin/websnap-framework.js"
work="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2> /dev/null || true; done
  for p in "${pids[@]}"; do wait "$p" 2> /dev/null || true; done
  rm -rf -- "$work"
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*"; exit 1; }
free_port() { node -e 's=require("net").createServer().listen(0,"127.0.0.1",()=>{console.log(s.address().port);s.close()})'; }

export NUXT_TELEMETRY_DISABLED=1 ASTRO_TELEMETRY_DISABLED=1 NG_CLI_ANALYTICS=false
export npm_config_audit=false npm_config_fund=false npm_config_update_notifier=false

# Polls an HTTP URL until the body contains the expected text.
expect_http() {
  local url="$1" want="$2" body=""
  for _ in $(seq 150); do
    body="$(curl -fsS "$url" 2> /dev/null || true)"
    [[ "$body" == *"$want"* ]] && return 0
    sleep 0.2
  done
  echo "$body" | head -c 2000
  fail "$url did not contain: $want"
}

declare -A installed=()
check() {
  local target="$1" want="$2" kind="$3"
  local name="${target%%:*}" mode=""
  [[ "$target" == *:* ]] && mode="${target#*:}"
  local project="$repo/examples/frameworks/$name"
  local release="$work/$target/site" store="$work/$target/store"
  step "$target: install and build"
  if [[ -z "${installed[$name]:-}" ]]; then
    (cd "$project" && npm ci)
    installed[$name]=1
  fi
  # Another mode's output must not be mistaken for this one's.
  (cd "$project" && rm -rf dist build .output)
  if [[ -z "$mode" ]]; then
    (cd "$project" && npm run build)
  elif node -e 'process.exit(require(process.argv[1]).scripts["build:" + process.argv[2]] ? 0 : 1)' \
    "$project/package.json" "$mode"; then
    (cd "$project" && npm run "build:$mode")
  else
    (cd "$project" && WEBSNAP_EXAMPLE_MODE="$mode" npm run build)
  fi
  name="$target"

  step "$name: pack, push and activate"
  node "$cli" "$project" --store "$store" --push "$release" --activate --json > "$work/$name.json"
  cat "$work/$name.json"
  local framework current
  framework="$(node -p "require('$work/$name.json').framework")"
  [[ "$framework" == "${target%%:*}" ]] || fail "detected $framework, expected ${target%%:*}"
  current="$(realpath "$release/current")"
  [[ -d "$current" ]] || fail "no activated release"

  local server install start
  server="$(node -p "require('$work/$name.json').runtime.server ?? ''")"
  case "$kind" in
    server) [[ -n "$server" ]] || fail "expected a server build, the preset found a static site" ;;
    static) [[ -z "$server" ]] || fail "expected a static site, the preset found a server ($server)" ;;
  esac
  install="$(node -p "require('$work/$name.json').runtime.install ?? ''")"
  start="$(node -p "require('$work/$name.json').runtime.start ?? ''")"
  local port
  port="$(free_port)"
  if [[ -z "$server" ]]; then
    step "$name: serve the static release"
    [[ -f "$current/index.html" ]] || fail "no index.html in the release"
    (cd "$current" && exec node -e '
      const http = require("http"), fs = require("fs"), path = require("path")
      http.createServer((req, res) => {
        let p = path.join(process.cwd(), decodeURIComponent(req.url.split("?")[0]))
        if (fs.existsSync(p) && fs.statSync(p).isDirectory()) p = path.join(p, "index.html")
        fs.readFile(p, (e, b) => { res.statusCode = e ? 404 : 200; res.end(e ? "" : b) })
      }).listen(+process.argv[1], "127.0.0.1")' "$port") &
    pids+=($!)
  else
    step "$name: install production dependencies and start the server"
    if [[ -n "$install" ]]; then
      [[ "$install" == "npm ci --omit=dev" ]] || fail "unexpected install command: $install"
      (cd "$current" && npm ci --omit=dev)
    fi
    [[ -f "$current/$server" ]] || fail "server entry $server missing from the release"
    if [[ -n "$start" ]]; then
      [[ "$start" == "npx react-router-serve server/index.js" ]] || fail "unexpected start command: $start"
      (cd "$current" && PORT="$port" HOST=127.0.0.1 exec npx --no-install react-router-serve server/index.js) &
    else
      (cd "$current" && PORT="$port" HOST=127.0.0.1 exec node "$server") &
    fi
    pids+=($!)
  fi
  expect_http "http://127.0.0.1:$port/" "$want"
  echo "ok: $name served \"$want\" from the activated release"
  kill "${pids[-1]}" 2> /dev/null || true
  wait "${pids[-1]}" 2> /dev/null || true
  unset 'pids[-1]'
}

# What each build serves at /, and whether it is a server or a static site.
declare -A expect=(
  [astro]="Rendered at build time" [astro:server]="Rendered on the server"
  [angular]="websnap-example-angular" [angular:ssr]="Rendered on the server"
  [sveltekit]="Rendered on the server" [sveltekit:static]="Rendered at build time"
  [nuxt]="Rendered on the server" [nuxt:generate]="Rendered at build time"
  [react-router]="Rendered on the server" [react-router:spa]="Rendered at build time"
)
declare -A kinds=(
  [astro]=static [astro:server]=server
  [angular]=static [angular:ssr]=server
  [sveltekit]=server [sveltekit:static]=static
  [nuxt]=server [nuxt:generate]=static
  [react-router]=server [react-router:spa]=static
)
targets=("$@")
[[ ${#targets[@]} -gt 0 ]] || targets=(astro astro:server angular angular:ssr sveltekit sveltekit:static
  nuxt nuxt:generate react-router react-router:spa)
for t in "${targets[@]}"; do
  [[ -n "${expect[$t]:-}" ]] || fail "unknown target $t"
  check "$t" "${expect[$t]}" "${kinds[$t]}"
done
printf '\nAll framework builds served from activated releases.\n'
