#!/usr/bin/env bash
# End-to-end test of the container image: websnap-ci in one container pushes
# signed releases over SSH to a server container whose authorized_keys pins
# the signature policy with a forced command.
#
#   IMAGE=websnap:ci e2e/container.sh
set -euo pipefail

image="${IMAGE:-websnap:ci}"
tag="websnap-e2e-$$"
net="$tag"
work="$(mktemp -d)"
cleanup() {
  docker rm -f "$tag-server" > /dev/null 2>&1 || true
  docker network rm "$net" > /dev/null 2>&1 || true
  docker rmi -f "$tag-server-image" > /dev/null 2>&1 || true
  rm -rf -- "$work"
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
# Run as a uid the image has no account for, as CI agents often do.
uid="$(id -u)"; gid="$(id -g)"
if [[ "$uid" == 0 ]]; then uid=4321; gid=4321; fi
chmod 777 "$work"
in_image() { docker run --rm -u "$uid:$gid" -e HOME=/work -v "$work:/work" -w /work "$image" "$@"; }

step "keys"
in_image websnap key generate -q -o /work/release.key
public="$(in_image websnap --json key public /work/release.key | grep -o 'ed25519:[0-9a-f]*')"
ssh-keygen -q -t ed25519 -N '' -C deploy -f "$work/deploy_ssh"
chmod 644 "$work/deploy_ssh" # readable by the client uid; websnap-ci copies it to a private file

step "server image"
mkdir "$work/server"
cat > "$work/server/Dockerfile" <<DOCKERFILE
FROM $image
RUN apt-get update && apt-get install -y --no-install-recommends openssh-server \\
 && rm -rf /var/lib/apt/lists/* && mkdir -p /run/sshd \\
 && useradd -m -s /bin/sh deploy && mkdir -p /srv/app /home/deploy/.ssh \\
 && chown deploy:deploy /srv/app && passwd -d deploy
COPY authorized_keys /home/deploy/.ssh/authorized_keys
COPY release.pub /etc/websnap/release.pub
RUN chown -R deploy:deploy /home/deploy/.ssh && chmod 700 /home/deploy/.ssh \\
 && chmod 600 /home/deploy/.ssh/authorized_keys && ssh-keygen -A
CMD ["/usr/sbin/sshd", "-D", "-e"]
DOCKERFILE
echo "$public" > "$work/server/release.pub"
printf 'command="WEBSNAP_STORE= websnap serve --root /srv/app --trusted-key /etc/websnap/release.pub --require-signature",restrict %s\n' \
  "$(cat "$work/deploy_ssh.pub")" > "$work/server/authorized_keys"
docker build -q -t "$tag-server-image" "$work/server" > /dev/null
docker network create "$net" > /dev/null
docker run -d --name "$tag-server" --network "$net" --network-alias server "$tag-server-image" > /dev/null
for _ in $(seq 50); do
  docker exec "$tag-server" sh -c 'ssh-keyscan -t ed25519 localhost 2>/dev/null' | sed 's/^localhost/server/' > "$work/known_hosts" || true
  [[ -s "$work/known_hosts" ]] && break
  sleep 0.2
done
[[ -s "$work/known_hosts" ]] || { echo "sshd did not start"; docker logs "$tag-server"; exit 1; }

client() {
  docker run --rm --network "$net" -u "$uid:$gid" -e HOME=/work -v "$work:/work" -w /work \
    -e WEBSNAP_PATH=dist -e WEBSNAP_STORE=/work/store -e WEBSNAP_DESTINATION=ssh://deploy@server/srv/app \
    -e WEBSNAP_ACTIVATE=true -e WEBSNAP_SSH_PRIVATE_KEY=/work/deploy_ssh \
    -e WEBSNAP_SSH_KNOWN_HOSTS="$(cat "$work/known_hosts")" -e WEBSNAP_DOTENV=/work/snapshot.env \
    "$@" "$image" websnap-ci
}
served() { docker exec "$tag-server" cat "/srv/app/current/$1"; }

step "unsigned release is refused by the server"
mkdir -p "$work/dist/assets"; chmod -R 777 "$work/dist"
echo '<h1>v1</h1>' > "$work/dist/index.html"
head -c 3000000 /dev/urandom > "$work/dist/assets/app.bin"
if client > "$work/unsigned.log" 2>&1; then
  cat "$work/unsigned.log"; echo "FAIL: unsigned push was accepted"; exit 1
fi
grep -q 'not signed by a trusted key' "$work/unsigned.log" || { cat "$work/unsigned.log"; exit 1; }
echo "refused: $(grep -o 'not signed by a trusted key' "$work/unsigned.log")"

step "signed first release"
client -e WEBSNAP_SIGNING_KEY="$(cat "$work/release.key")" | tee "$work/v1.log"
[[ "$(served index.html)" == '<h1>v1</h1>' ]]
grep -q '^WEBSNAP_SNAPSHOT=b3:' "$work/snapshot.env"

step "signed second release sends only the change"
echo '<h1>v2</h1>' > "$work/dist/index.html"
client -e WEBSNAP_SIGNING_KEY=/work/release.key | tee "$work/v2.log"
[[ "$(served index.html)" == '<h1>v2</h1>' ]]
sent="$(grep 'Payload sent' "$work/v2.log" | grep -o '[0-9.]* [KMG]\?i\?B' | head -1)"
echo "second payload: $sent"
grep -q 'Payload sent: *[0-9]* B ' "$work/v2.log" || { echo "FAIL: expected a payload of bytes, got $sent"; exit 1; }

step "secrets do not reach websnap's environment"
docker run --rm -u "$uid:$gid" -e HOME=/work -v "$work:/work" -w /work \
  -e WEBSNAP_PATH=dist -e WEBSNAP_STORE=/work/store -e WEBSNAP_SIGNING_KEY=/work/release.key \
  --entrypoint bash "$image" -c 'mkdir -p /tmp/b && printf "#!/bin/sh\nenv > /work/env.txt\nexec /usr/local/bin/websnap \"\$@\"\n" > /tmp/b/websnap && chmod +x /tmp/b/websnap && PATH=/tmp/b:$PATH websnap-ci > /dev/null'
grep -q '^WEBSNAP_PATH=dist$' "$work/env.txt" || { echo "FAIL: wrapper did not run"; exit 1; }
if grep -q 'WEBSNAP_SIGNING_KEY' "$work/env.txt"; then echo "FAIL: key in environment"; exit 1; fi
echo "ok"

echo; echo "container end-to-end test passed"
