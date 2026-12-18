#!/usr/bin/env bash
# Installs a pinned websnap release for the runner's platform after checking
# its SHA-256 against the release's SHA256SUMS.
set -euo pipefail

# A fresh private directory: a predictable path under a shared /tmp could be
# created first by another user.
bin_dir="$(mktemp -d "${RUNNER_TEMP:-/tmp}/websnap-bin.XXXXXX")"

if [[ -n "${WEBSNAP_BINARY:-}" ]]; then
  cp "$WEBSNAP_BINARY" "$bin_dir/"
  echo "$bin_dir" >> "$GITHUB_PATH"
  exit 0
fi

version="${WEBSNAP_VERSION#v}"
if [[ -z "$version" ]]; then
  echo "::error::set version (a release such as 0.1.0) or binary" >&2
  exit 1
fi
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$ ]]; then
  echo "::error::version must be a release number such as 0.1.0" >&2
  exit 1
fi

case "${RUNNER_OS}-${RUNNER_ARCH}" in
  Linux-X64) target=x86_64-unknown-linux-gnu ext=tar.gz ;;
  Linux-ARM64) target=aarch64-unknown-linux-gnu ext=tar.gz ;;
  macOS-X64) target=x86_64-apple-darwin ext=tar.gz ;;
  macOS-ARM64) target=aarch64-apple-darwin ext=tar.gz ;;
  Windows-X64) target=x86_64-pc-windows-msvc ext=zip ;;
  *)
    echo "::error::no websnap release for ${RUNNER_OS} ${RUNNER_ARCH}" >&2
    exit 1
    ;;
esac

repo="${WEBSNAP_REPOSITORY:-mgshuheb/websnap}"
asset="websnap-${version}-${target}.${ext}"
base="https://github.com/${repo}/releases/download/v${version}"
tmp="$(mktemp -d)"
curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$tmp/$asset" "$base/$asset"
curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"

expected="$(awk -v a="$asset" '$2 == a || $2 == "*"a { print $1 }' "$tmp/SHA256SUMS")"
if command -v sha256sum >/dev/null; then
  actual="$(sha256sum "$tmp/$asset" | awk '{ print $1 }')"
else
  actual="$(shasum -a 256 "$tmp/$asset" | awk '{ print $1 }')"
fi
if [[ -z "$expected" || "$expected" != "$actual" ]]; then
  echo "::error::checksum mismatch for $asset" >&2
  exit 1
fi

if [[ "$ext" == zip ]]; then
  unzip -q -o "$tmp/$asset" -d "$bin_dir"
else
  tar -xzf "$tmp/$asset" -C "$bin_dir"
fi
rm -rf "$tmp"
echo "$bin_dir" >> "$GITHUB_PATH"
