#!/usr/bin/env bash
# Builds three successive releases of examples/rails, as the Rails preset
# packs them (vendored gems, precompiled assets, the preset's exclusions),
# and runs the harness's app scenarios on them:
#
#   1. first deploy
#   2. a view and a migration change
#   3. a gem update (puma 8.1.4 -> 8.2.0, a native extension)
#
# Usage: benchmarks/rails.sh WORK [suite options...]
#   e.g. benchmarks/rails.sh /tmp/wsr --ssh root@127.0.0.1:2222 --reps 3 --out rails.json
#
# Needs Ruby with Bundler, network access to rubygems.org, rsync, zstd, an SSH
# server as for the network scenarios, and release builds of websnap and
# websnap-bench. The releases are built in one workspace, so files a change
# does not touch keep their modification times, as in a CI cache or a build
# server; that is rsync's best case.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
work="${1:?usage: benchmarks/rails.sh WORK [suite options...]}"
shift
mkdir -p "$work"
work="$(cd "$work" && pwd)"
websnap="${WEBSNAP_BIN:-$repo/target/release/websnap}"
bench="${WEBSNAP_BENCH_BIN:-$repo/target/release/websnap-bench}"

# The preset's exclusions as rsync filters, anchored at the application root.
mapfile -t excludes < <(ruby -I "$repo/ruby/lib" -r websnap/rails -e '
  Websnap::Rails::EXCLUDE.each { |p| puts "--exclude=/#{p.end_with?("/**") ? p.delete_suffix("**") : p}" }
  puts "--exclude=/.git/"')

snapshot() {
  rm -rf "${work:?}/${1:?}"
  rsync -a "${excludes[@]}" "$work/build/" "$work/$1/"
}

build() {
  bundle config set --local path vendor/bundle > /dev/null
  bundle config set --local without "development test" > /dev/null
  bundle config set --local deployment false > /dev/null
  bundle lock "$@" > /dev/null
  bundle config set --local deployment true > /dev/null
  bundle install --quiet
  bundle clean > /dev/null
  SECRET_KEY_BASE_DUMMY=1 RAILS_ENV=production bin/rails assets:precompile > /dev/null
}

rm -rf "$work/build"
cp -R "$repo/examples/rails" "$work/build"
cd "$work/build"
rm -rf .bundle vendor/bundle public/assets

echo "== release 1: puma 8.1.4"
sed -i 's|^gem "puma".*|gem "puma", "8.1.4"|' Gemfile
build
snapshot r1

echo "== release 2: a view and a migration"
sed -i 's|<h1>Items</h1>|<h1>Stock</h1>|' app/views/items/index.html.erb
cat > db/migrate/20261214000000_add_price_to_items.rb << 'EOF'
class AddPriceToItems < ActiveRecord::Migration[8.1]
  def change
    add_column :items, :price, :integer
  end
end
EOF
build
snapshot r2

echo "== release 3: puma 8.2.0"
sed -i 's|^gem "puma".*|gem "puma", "8.2.0"|' Gemfile
build --update puma --conservative
snapshot r3
cd "$work"

for r in r1 r2 r3; do
  printf '%s: %s bytes, %s files, puma %s\n' "$r" "$(du -sb "$r" | cut -f1)" "$(find "$r" -type f | wc -l)" \
    "$(grep -o '^    puma ([^)]*)' "$r/Gemfile.lock" | tr -dc '0-9.')"
done

"$bench" suite --work "$work/suite" --websnap "$websnap" --groups app \
  --app "first deploy=$work/r1" --app "view and migration=$work/r2" --app "gem update=$work/r3" "$@"
