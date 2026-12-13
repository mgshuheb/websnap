#!/usr/bin/env bash
# End-to-end test of the mgshuheb.websnap Ansible collection against moto's
# S3 server: the install role, the sync, push and rollback modules (check
# mode, idempotency, signature refusal) and, where systemd runs and the
# script may use sudo, the follow role's service picking up a new release.
#
# Needs: websnap built (WEBSNAP, default target/release/websnap), python3
# with ansible-core, moto[server] and boto3 (PYTHON).
#
#   PYTHON=venv/bin/python e2e/ansible.sh
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
websnap="$(realpath "${WEBSNAP:-$repo/target/release/websnap}")"
python="${PYTHON:-python3}"
bindir="$(dirname "$(command -v "$python")")"
work="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2> /dev/null || true; done
  for p in "${pids[@]}"; do wait "$p" 2> /dev/null || true; done
  if [[ -n "${follow_unit:-}" ]]; then
    sudo systemctl disable --now "$follow_unit" > /dev/null 2>&1 || true
    sudo rm -f "/etc/systemd/system/$follow_unit.service" "/etc/websnap/e2e.env"
    sudo systemctl daemon-reload || true
    sudo rm -rf /srv/websnap-e2e /opt/websnap-e2e
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*"; exit 1; }
free_port() { "$python" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
wait_port() { for _ in $(seq 100); do (echo > "/dev/tcp/127.0.0.1/$1") 2> /dev/null && return 0; sleep 0.1; done; return 1; }

# The collection is used from the checkout, as ansible-galaxy would install it.
mkdir -p "$work/collections/ansible_collections/mgshuheb"
ln -s "$repo/ansible" "$work/collections/ansible_collections/mgshuheb/websnap"
export ANSIBLE_COLLECTIONS_PATH="$work/collections"
export ANSIBLE_LOCAL_TEMP="$work/ansible-tmp" ANSIBLE_REMOTE_TEMP="$work/ansible-tmp"
ANSIBLE_PYTHON_INTERPRETER="$(command -v "$python")"
export ANSIBLE_PYTHON_INTERPRETER
export ANSIBLE_NOCOLOR=1 ANSIBLE_DEPRECATION_WARNINGS=0 ANSIBLE_LOCALHOST_WARNING=0
export ANSIBLE_INVENTORY_UNPARSED_WARNING=0
playbook() { PYTHONWARNINGS=ignore "$bindir/ansible-playbook" -i localhost, -c local "$@"; }

s3_port="$(free_port)"
"$python" -m moto.server -H 127.0.0.1 -p "$s3_port" > "$work/moto.log" 2>&1 & pids+=($!)
wait_port "$s3_port" || { cat "$work/moto.log"; fail "moto did not start"; }
export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_REGION=us-east-1
export AWS_ENDPOINT_URL="http://127.0.0.1:$s3_port"
"$python" -c '
import boto3, os
boto3.client("s3", endpoint_url=os.environ["AWS_ENDPOINT_URL"]).create_bucket(Bucket="releases")'

# The publisher side: a signed release in s3://releases/shop.
export WEBSNAP_STORE="$work/publisher"
mkdir -p "$work/app/assets"
echo '<h1>v1</h1>' > "$work/app/index.html"
head -c 2000000 /dev/urandom > "$work/app/assets/bundle.bin"
"$websnap" key generate -q -o "$work/release.key"
"$websnap" key generate -q -o "$work/other.key"
public="$("$websnap" --json key public "$work/release.key" | grep -o 'ed25519:[0-9a-f]*')"
publish() { "$websnap" pack -q "$work/app" --name "$1" --sign "${2:-$work/release.key}" && "$websnap" push -q "$1" s3://releases/shop --allow-http; }
publish production
v1="$("$websnap" --json inspect production | "$python" -c 'import json,sys; print(json.load(sys.stdin)["descriptor"]["snapshot"])')"

step "install role: copy the binary, then nothing to do"
cat > "$work/install.yml" <<YAML
- hosts: localhost
  gather_facts: false
  roles:
    - role: mgshuheb.websnap.install
      websnap_binary_src: $websnap
      websnap_install_dir: $work/bin
YAML
mkdir -p "$work/bin"
playbook "$work/install.yml" > "$work/out" || { cat "$work/out"; fail "install role failed"; }
grep -q 'changed=1' "$work/out" || { cat "$work/out"; fail "first install did not change"; }
playbook "$work/install.yml" > "$work/out" || { cat "$work/out"; fail "install role failed"; }
grep -q 'changed=0' "$work/out" || { cat "$work/out"; fail "second install was not idempotent"; }
"$work/bin/websnap" --version

# The module tests are plays whose assertions run inside Ansible.
cat > "$work/vars.yml" <<YAML
exe: $work/bin/websnap
root: $work/srv/shop
key: "$public"
YAML
cat > "$work/defaults.yml" <<'YAML'
mgshuheb.websnap.websnap_sync:
  executable: "{{ exe }}"
  source: s3://releases/shop
  ref: production
  root: "{{ root }}"
  trusted_keys: ["{{ key }}"]
  require_signature: true
  allow_http: true
mgshuheb.websnap.websnap_rollback:
  executable: "{{ exe }}"
  root: "{{ root }}"
mgshuheb.websnap.websnap_push:
  executable: "{{ exe }}"
YAML
play() {
  local name="$1"; shift
  {
    printf -- '- hosts: localhost\n  gather_facts: false\n  vars_files: [%s]\n' "$work/vars.yml"
    printf '  module_defaults: %s\n' "$("$python" -c 'import json,sys,yaml; print(json.dumps(yaml.safe_load(open(sys.argv[1]))))' "$work/defaults.yml")"
    printf '  tasks:\n'
    cat
  } > "$work/$name.yml"
  playbook "$work/$name.yml" "$@" > "$work/out" 2>&1 || { cat "$work/out"; fail "$name"; }
  grep -E '^localhost' "$work/out"
}

step "sync: check mode, change, idempotent"
play sync-v1 -e "v1=$v1" <<'YAML'
    - mgshuheb.websnap.websnap_sync:
      check_mode: true
      register: r
    - ansible.builtin.stat: { path: "{{ root }}/current" }
      register: st
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v1
          - not st.stat.exists
    - mgshuheb.websnap.websnap_sync:
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v1
          - r.fetched_bytes > 2000000
          - "'previous' not in r"
    - mgshuheb.websnap.websnap_sync:
      register: r
    - ansible.builtin.assert:
        that:
          - r is not changed
          - r.fetched_bytes == 0
    - ansible.builtin.assert:
        that: lookup('file', root + '/current/index.html') == '<h1>v1</h1>'
YAML

step "a one-file change: small fetch, then rollback"
echo '<h1>v2</h1>' > "$work/app/index.html"
publish production
v2="$("$websnap" --json inspect production | "$python" -c 'import json,sys; print(json.load(sys.stdin)["descriptor"]["snapshot"])')"
play sync-v2 -e "v1=$v1 v2=$v2" <<'YAML'
    - mgshuheb.websnap.websnap_sync:
      check_mode: true
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v2
          - lookup('file', root + '/current/index.html') == '<h1>v1</h1>'
    - mgshuheb.websnap.websnap_sync:
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v2
          - r.previous == v1
          - r.fetched_bytes < 10000
          - r.reused_bytes >= 2000000
    - mgshuheb.websnap.websnap_rollback:
      check_mode: true
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v1
          - r.previous == v2
          - lookup('file', root + '/current/index.html') == '<h1>v2</h1>'
    - mgshuheb.websnap.websnap_rollback:
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v1
          - lookup('file', root + '/current/index.html') == '<h1>v1</h1>'
    - mgshuheb.websnap.websnap_rollback:
        snapshot: "{{ v1 }}"
      register: r
    - ansible.builtin.assert:
        that:
          - r is not changed
    - mgshuheb.websnap.websnap_rollback:
        snapshot: "{{ v2[:16] }}"
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v2
          - lookup('file', root + '/current/index.html') == '<h1>v2</h1>'
YAML

step "rollback with server-side hooks"
cat > "$work/fail.hooks.toml" <<'TOML'
[[before_activate]]
command = ["false"]
TOML
cat > "$work/log.hooks.toml" <<TOML
[[after_activate]]
command = ["sh", "-c", 'echo "\$WEBSNAP_EVENT \$WEBSNAP_SNAPSHOT \$WEBSNAP_PREVIOUS" > "\$1"', "sh", "$work/hook.log"]
TOML
chmod 0600 "$work/fail.hooks.toml" "$work/log.hooks.toml"
play hooks -e "v1=$v1 v2=$v2 work=$work" <<'YAML'
    - mgshuheb.websnap.websnap_rollback:
        hooks: "{{ work }}/fail.hooks.toml"
      register: r
      ignore_errors: true
    - ansible.builtin.assert:
        that:
          - r is failed
          - r.kind == 'hook'
          - "'before_activate hook' in r.msg"
          - lookup('file', root + '/current/index.html') == '<h1>v2</h1>'
    - mgshuheb.websnap.websnap_rollback:
        hooks: "{{ work }}/log.hooks.toml"
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v1
          - lookup('file', work + '/hook.log') == 'after_activate ' + v1 + ' ' + v2
    - mgshuheb.websnap.websnap_sync:
        hooks: "{{ work }}/log.hooks.toml"
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v2
          - lookup('file', work + '/hook.log') == 'after_activate ' + v2 + ' ' + v1
YAML

step "push to a release root: changed, then unchanged"
play push -e "v2=$v2 dest=$work/pushed store=$WEBSNAP_STORE" <<'YAML'
    - mgshuheb.websnap.websnap_push:
        snapshot: production
        dest: "{{ dest }}"
        store: "{{ store }}"
        activate: true
      register: r
    - ansible.builtin.assert:
        that:
          - r is changed
          - r.snapshot == v2
          - r.payload_bytes > 2000000
    - mgshuheb.websnap.websnap_push:
        snapshot: production
        dest: "{{ dest }}"
        store: "{{ store }}"
        activate: true
      register: r
    - ansible.builtin.assert:
        that:
          - r is not changed
          - r.payload_bytes == 0
    - ansible.builtin.assert:
        that: lookup('file', dest + '/current/index.html') == '<h1>v2</h1>'
YAML

step "a release signed by another key is refused"
echo '<h1>v3</h1>' > "$work/app/index.html"
publish production "$work/other.key"
play untrusted <<'YAML'
    - mgshuheb.websnap.websnap_sync:
      register: r
      ignore_errors: true
    - ansible.builtin.assert:
        that:
          - r is failed
          - r.kind is string
          - lookup('file', root + '/current/index.html') == '<h1>v2</h1>'
    - ansible.builtin.debug: { msg: "refused: {{ r.kind }}: {{ r.msg }}" }
YAML
grep -o 'refused: [^"]*' "$work/out"

step "follow role"
cat > "$work/follow.yml" <<YAML
- hosts: localhost
  gather_facts: false
  become: true
  vars:
    # The service user runs the initial sync; it may not read a virtualenv.
    ansible_python_interpreter: /usr/bin/python3
  roles:
    - role: mgshuheb.websnap.follow
      websnap_follow_name: e2e
      websnap_follow_source: s3://releases/shop
      websnap_follow_ref: staging
      websnap_follow_root: /srv/websnap-e2e
      websnap_follow_interval: 1s
      websnap_follow_trusted_keys: ["$public"]
      websnap_follow_allow_http: true
      websnap_follow_executable: /opt/websnap-e2e/bin/websnap
      websnap_follow_hooks:
        after_activate:
          - command: [/bin/sh, -c, 'echo "\$WEBSNAP_SNAPSHOT" > "\$WEBSNAP_ROOT/activated"']
            timeout: 10
      websnap_follow_environment:
        AWS_ACCESS_KEY_ID: test
        AWS_SECRET_ACCESS_KEY: test
        AWS_REGION: us-east-1
        AWS_ENDPOINT_URL: $AWS_ENDPOINT_URL
YAML
"$python" -c '
import json, sys, yaml
role = yaml.safe_load(open(sys.argv[1]))[0]["roles"][0]
role.pop("role")
defaults = yaml.safe_load(open(sys.argv[2]))
defaults.update(role)
defaults["websnap_follow_user"] = defaults["websnap_follow_group"] = "websnap"
json.dump(defaults, open(sys.argv[3], "w"))' "$work/follow.yml" "$repo/ansible/roles/follow/defaults/main.yml" "$work/follow-vars.json"
echo '<h1>staging 1</h1>' > "$work/app/index.html"
publish staging
if [[ -d /run/systemd/system ]] && sudo -n true 2> /dev/null; then
  follow_unit="websnap-follow-e2e"
  # The service has a private /tmp, so the binary is installed outside it.
  sudo install -D -m 0755 "$websnap" /opt/websnap-e2e/bin/websnap
  playbook "$work/follow.yml" > "$work/out" 2>&1 || { cat "$work/out"; fail "follow role failed"; }
  grep -E '^localhost' "$work/out"
  [[ "$(cat /srv/websnap-e2e/current/index.html)" == "<h1>staging 1</h1>" ]] || fail "follow role did not sync"
  [[ "$(sudo stat -c '%a %U' /etc/websnap/e2e.env)" == "600 root" ]] || fail "environment file is readable by others"
  systemctl is-active --quiet "$follow_unit" || { sudo journalctl -u "$follow_unit" --no-pager; fail "service is not running"; }
  playbook "$work/follow.yml" > "$work/out" 2>&1 || { cat "$work/out"; fail "follow role failed"; }
  grep -q 'changed=0' "$work/out" || { cat "$work/out"; fail "second follow run was not idempotent"; }
  echo '<h1>staging 2</h1>' > "$work/app/index.html"
  publish staging
  for _ in $(seq 100); do
    [[ "$(cat /srv/websnap-e2e/current/index.html)" == "<h1>staging 2</h1>" ]] && break
    sleep 0.2
  done
  [[ "$(cat /srv/websnap-e2e/current/index.html)" == "<h1>staging 2</h1>" ]] || { sudo journalctl -u "$follow_unit" --no-pager; fail "service did not pick up the new release"; }
  [[ "$(cat /srv/websnap-e2e/activated)" == "$("$websnap" --json inspect staging | "$python" -c 'import json,sys; print(json.load(sys.stdin)["descriptor"]["snapshot"])')" ]] \
    || { sudo journalctl -u "$follow_unit" --no-pager; fail "the after_activate hook did not run in the service"; }
  [[ "$(sudo stat -c '%a %U' /etc/websnap/e2e.hooks.toml)" == "644 root" ]] || fail "hooks file is writable by others"
  echo "the service activated the new release and ran its hook"
  sudo systemd-analyze security "$follow_unit" --no-pager | tail -1
else
  # Without systemd, render the unit and have systemd check it.
  echo "systemd is not running here; checking the rendered unit only"
  "$bindir/ansible" localhost -i localhost, -c local -m ansible.builtin.template \
    -a "src=$repo/ansible/roles/follow/templates/websnap-follow.service.j2 dest=$work/websnap-follow-e2e.service" \
    -e "@$work/follow-vars.json" > "$work/out" 2>&1 || { cat "$work/out"; fail "template failed"; }
  cat "$work/websnap-follow-e2e.service"
  grep -q -- '--hooks /etc/websnap/e2e.hooks.toml' "$work/websnap-follow-e2e.service" || fail "the unit does not pass --hooks"
  "$bindir/ansible" localhost -i localhost, -c local -m ansible.builtin.template \
    -a "src=$repo/ansible/roles/follow/templates/hooks.toml.j2 dest=$work/e2e.hooks.toml mode=0600" \
    -e "@$work/follow-vars.json" > "$work/out" 2>&1 || { cat "$work/out"; fail "hooks template failed"; }
  cat "$work/e2e.hooks.toml"
  # websnap itself parses the rendered file: a rollback to the current release runs no hook.
  "$websnap" rollback --root "$work/srv/shop" --hooks "$work/e2e.hooks.toml" "$v2" > /dev/null || fail "websnap rejected the rendered hooks file"
  if command -v systemd-analyze > /dev/null; then
    # verify wants the binary to exist at its path; it does.
    systemd-analyze verify "$work/websnap-follow-e2e.service" 2>&1 | grep -v -e 'network-online.target' -e 'Failed to put bus name' -e 'Failed to connect' | tee "$work/verify"
    if grep -qi 'error\|unknown' "$work/verify"; then fail "systemd-analyze verify"; fi
  fi
fi

echo
echo "PASS: ansible"
