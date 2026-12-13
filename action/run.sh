#!/usr/bin/env bash
# Packs IN_PATH, optionally signs and exports it, and pushes it. Inputs come
# from environment variables, never from interpolated script text.
set -euo pipefail

args=(--json)
if [[ -n "${IN_STORE:-}" ]]; then args+=(--store "$IN_STORE"); fi

pack=(pack)
if [[ -n "${IN_NAME:-}" ]]; then pack+=(--name "$IN_NAME"); fi
if [[ -n "${IN_OUTPUT:-}" ]]; then pack+=(--output "$IN_OUTPUT"); fi
if [[ -n "${IN_DESCRIPTOR:-}" ]]; then pack+=(--descriptor "$IN_DESCRIPTOR"); fi

key_file=""
cleanup() { if [[ -n "$key_file" ]]; then rm -f "$key_file"; fi; }
trap cleanup EXIT
if [[ -n "${IN_KEY:-}" ]]; then
  key_file="$(umask 077 && mktemp "${RUNNER_TEMP:-/tmp}/websnap-key.XXXXXX")"
  printf '%s\n' "$IN_KEY" > "$key_file"
  pack+=(--sign "$key_file")
fi
# The key is in the file now; keep it out of every child's environment.
unset IN_KEY
# Positionals follow --, so a path or destination starting with - is never
# read as an option.
pack+=(-- "$IN_PATH")

report="$(websnap "${args[@]}" "${pack[@]}")"
snapshot="$(printf '%s' "$report" | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>console.log(JSON.parse(s).snapshot))')"
{
  echo "snapshot=$snapshot"
  echo "report=$(printf '%s' "$report" | tr -d '\n')"
} >> "$GITHUB_OUTPUT"
echo "Snapshot $snapshot"

websnap "${args[@]}" verify "$snapshot" > /dev/null

if [[ -n "${IN_DESTINATION:-}" ]]; then
  push=(push)
  if [[ "${IN_ACTIVATE:-false}" == true ]]; then push+=(--activate); fi
  if [[ "${IN_PREVIEW:-false}" == true ]]; then push+=(--preview); fi
  push+=(-- "$snapshot" "$IN_DESTINATION")
  result="$(websnap "${args[@]}" "${push[@]}")"
  echo "push=$(printf '%s' "$result" | tr -d '\n')" >> "$GITHUB_OUTPUT"
  echo "$result"
fi
