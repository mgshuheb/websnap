#!/usr/bin/env bash
# Deploys examples/rails with Capistrano and websnap to a local sshd, serves
# it with puma, and checks shared data, migrations, small transfers, a
# Capistrano rollback and an automatic rollback after a failed health check.
#
# Needs Ruby with Bundler, the capistrano gem, an OpenSSH server (sshd) and a
# release build of websnap (or WEBSNAP_BIN). Starts sshd on 127.0.0.1 as
# root (with sudo when not root) for the current user.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
websnap="${WEBSNAP_BIN:-$repo/target/release/websnap}"
ssh_port="${SSH_PORT:-2222}"
app_port="${APP_PORT:-3999}"
work="$(mktemp -d)"
sudo=""
[[ "$(id -u)" == 0 ]] || sudo="sudo"

cleanup() {
  local pid
  pid="$(cat "$work/srv/shared/tmp/pids/server.pid" 2> /dev/null || true)"
  if [[ -n "$pid" ]]; then kill "$pid" 2> /dev/null || true; fi
  if [[ -f "$work/sshd.pid" ]]; then $sudo kill "$(cat "$work/sshd.pid")" 2> /dev/null || true; fi
  if [[ -n "${KEEP_WORK:-}" ]]; then echo "kept $work"; else rm -rf "$work"; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
page() { curl -fsS "http://127.0.0.1:$app_port/$1"; }

step "websnap gem, built and installed"
(cd "$repo/ruby" && gem build --silent websnap.gemspec -o "$work/websnap.gem")
gem install --local --no-document --silent "$work/websnap.gem"
command -v cap > /dev/null || fail "the capistrano gem is not installed"

step "application, built"
cp -R "$repo/examples/rails" "$work/app"
cd "$work/app"
rm -rf .bundle vendor/bundle public/assets
bundle config set --local deployment true
bundle config set --local without "development test"
bundle install --quiet
# Credentials and their key: the key never enters a snapshot.
RAILS_ENV=production EDITOR=true bin/rails credentials:edit > /dev/null

step "local sshd on port $ssh_port"
ssh-keygen -q -t ed25519 -N '' -f "$work/host_key"
ssh-keygen -q -t ed25519 -N '' -f "$work/deploy_key"
cp "$work/deploy_key.pub" "$work/authorized_keys"
chmod 600 "$work/authorized_keys"
echo "[127.0.0.1]:$ssh_port $(cat "$work/host_key.pub")" > "$work/known_hosts"
cat > "$work/sshd_config" <<EOF
Port $ssh_port
ListenAddress 127.0.0.1
HostKey $work/host_key
PidFile $work/sshd.pid
AuthorizedKeysFile $work/authorized_keys
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
StrictModes no
UsePAM ${SSHD_USE_PAM:-yes}
SetEnv PATH=$(dirname "$(command -v ruby)"):/usr/local/bin:/usr/bin:/bin
EOF
$sudo mkdir -p /run/sshd
$sudo /usr/sbin/sshd -f "$work/sshd_config" -E "$work/sshd.log"
for _ in $(seq 50); do [[ -s "$work/sshd.pid" ]] && break; sleep 0.1; done
ssh -i "$work/deploy_key" -o IdentitiesOnly=yes -o UserKnownHostsFile="$work/known_hosts" -o BatchMode=yes \
  -p "$ssh_port" "$(id -un)@127.0.0.1" true || { cat "$work/sshd.log"; fail "cannot log in to the local sshd"; }

DEPLOY_USER="$(id -un)"
export DEPLOY_USER SSH_PORT="$ssh_port" SSH_KEY="$work/deploy_key" KNOWN_HOSTS="$work/known_hosts"
export DEPLOY_TO="$work/srv" WEBSNAP_REMOTE="$websnap" APP_PORT="$app_port"
PATH="$(dirname "$websnap"):$PATH"
deploy() { cap e2e "$@" 2>&1 | tee "$work/cap.log"; return "${PIPESTATUS[0]}"; }

step "a deploy without the shared master key stops at the check"
if deploy deploy > /dev/null; then fail "deployed without config/master.key on the server"; fi
grep -q "config/master.key does not exist" "$work/cap.log" || fail "no message about the missing key"
[[ ! -e "$work/srv/current" ]] || fail "a release was activated"

step "first deploy"
mkdir -p "$work/srv/shared/config"
install -m 600 config/master.key "$work/srv/shared/config/master.key"
deploy deploy
v1="$(grep -o 'packed b3:[0-9a-f]*' "$work/cap.log" | cut -d' ' -f2)"
page "" | grep -q "<h1>Items</h1>" || fail "v1 is not served"
[[ -L "$work/srv/current/storage" && -f "$work/srv/shared/storage/production.sqlite3" ]] || fail "no shared database"
(cd "$work/srv/current" && RAILS_ENV=production bin/rails runner 'Item.create!(name: "kept")')

step "second deploy: a view and a migration change; gems are not sent again"
sed -i 's|<h1>Items</h1>|<h1>Stock</h1>|' app/views/items/index.html.erb
cat > db/migrate/20261214000000_add_price_to_items.rb <<'EOF'
class AddPriceToItems < ActiveRecord::Migration[8.1]
  def change
    add_column :items, :price, :integer
  end
end
EOF
deploy deploy
v2="$(grep -o 'packed b3:[0-9a-f]*' "$work/cap.log" | cut -d' ' -f2)"
sent="$(grep -o 'sent [0-9]* bytes' "$work/cap.log" | grep -o '[0-9]*')"
echo "sent $sent bytes for the second release"
(( sent < 200000 )) || fail "the second deploy sent $sent bytes"
page "" | grep -q "<h1>Stock</h1>" || fail "v2 is not served"
page "items" | grep -q "kept" || fail "the shared database lost its data"
(cd "$work/srv/current" && RAILS_ENV=production bin/rails runner 'exit Item.column_names.include?("price")') \
  || fail "the migration did not run"

step "cap deploy:rollback"
deploy deploy:rollback
page "" | grep -q "<h1>Items</h1>" || fail "rollback did not serve v1"
# shellcheck disable=SC2016 # Ruby code
[[ "$("$websnap" current --root "$work/srv" --json | ruby -rjson -e 'puts JSON.parse($stdin.read)["snapshot"]')" == "$v1" ]] \
  || fail "current is not v1"
ROLLBACK_RELEASE="$v2" deploy deploy:rollback
page "" | grep -q "<h1>Stock</h1>" || fail "rollback to a named release did not serve v2"

step "a release that fails its health check is rolled back"
# shellcheck disable=SC2016 # Ruby code
echo 'raise "broken release" if $PROGRAM_NAME.include?("puma")' > config/initializers/broken.rb
if deploy deploy; then fail "a broken release deployed"; fi
grep -q "rolled back to $v2" "$work/cap.log" || fail "no automatic rollback"
page "" | grep -q "<h1>Stock</h1>" || fail "v2 is not served after the rollback"

step "releases kept on the server"
ls "$work/srv/releases"
echo "rails e2e passed"
