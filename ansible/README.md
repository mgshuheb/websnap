# mgshuheb.websnap

Ansible modules and roles for [WebSnap](https://github.com/mgshuheb/websnap). Hosts pull releases from
object storage, or you push releases to them over SSH. Each release fetches only the content a host
lacks, verifies it and switches to it with an atomic rename.

| Content | What it does |
| --- | --- |
| `websnap_sync` module | Brings a release root to the snapshot a bucket reference or descriptor URL names. Idempotent; check mode reads only the descriptor. |
| `websnap_push` module | Sends a snapshot from the control node's store to a release root (`ssh://`) or bucket, optionally activating it. |
| `websnap_rollback` module | Activates the previous release, or a named retained one. Instant; check mode supported. |
| `install` role | Installs the binary from a GitHub release, verified against the release's `SHA256SUMS`, or copies a binary you provide. |
| `follow` role | Runs `websnap sync --every` as a hardened systemd service, so a host follows a reference without further runs. |

Requires ansible-core 2.16 or later, and websnap on the hosts that run the modules.

> **No release has been published yet.** The `install` role downloads a GitHub
> release, so until the first one it works only with a binary you provide
> (built with `cargo install --git https://github.com/mgshuheb/websnap websnap-cli`).

## Install

```sh
ansible-galaxy collection install git+https://github.com/mgshuheb/websnap.git#/ansible,main
```

## Pull from object storage

```yaml
- hosts: web
  become: true
  roles:
    - role: mgshuheb.websnap.install
      websnap_version: "0.1.0"
  tasks:
    - name: Serve the production release
      mgshuheb.websnap.websnap_sync:
        source: s3://releases/shop
        ref: production
        root: /srv/shop
        trusted_keys: ["ed25519:0f3a..."]
        require_signature: true
      environment:
        AWS_ACCESS_KEY_ID: "{{ vault_aws_access_key_id }}"
        AWS_SECRET_ACCESS_KEY: "{{ vault_aws_secret_access_key }}"
        AWS_REGION: eu-west-1
```

Point the web server at `/srv/shop/current`. Run the play again after publishing a new release, or let
the `follow` role do it continuously:

```yaml
- hosts: web
  become: true
  roles:
    - role: mgshuheb.websnap.install
    - role: mgshuheb.websnap.follow
      websnap_follow_name: shop
      websnap_follow_source: s3://releases/shop
      websnap_follow_ref: production
      websnap_follow_root: /srv/shop
      websnap_follow_interval: 30s
      websnap_follow_trusted_keys: ["ed25519:0f3a..."]
      websnap_follow_environment:
        AWS_ACCESS_KEY_ID: "{{ vault_aws_access_key_id }}"
        AWS_SECRET_ACCESS_KEY: "{{ vault_aws_secret_access_key }}"
        AWS_REGION: eu-west-1
```

The role syncs once, so the root serves the release before the play ends. It then installs and starts
`websnap-follow-shop.service`, which runs as an unprivileged system user, can write only the release
root, and reads its credentials from `/etc/websnap/shop.env` (root-only, mode 0600). Signatures are
required by default: the role fails unless `websnap_follow_trusted_keys` is set or
`websnap_follow_require_signature` is `false`.

## Activation hooks

`websnap_sync` and `websnap_rollback` take `hooks`, the path of a hooks file on the managed host (see
the websnap README). A failed hook fails the task with `kind: hook`. The `follow` role writes
`websnap_follow_hooks` to `/etc/websnap/<name>.hooks.toml`, owned by root, and passes it to the
service:

```yaml
      websnap_follow_hooks:
        after_activate:
          - command: [/usr/bin/curl, -fsS, -X, POST, "https://cache.example.com/purge"]
            timeout: 10
            on_failure: ignore
```

The service's hooks run as its unprivileged user inside its sandbox. They can make network requests
and write the release root, but they can't reload system services. To reload a web server after each
switch, use a hooks file with `websnap_sync` in a play that runs as root.

## Push over SSH

```yaml
- hosts: web
  serial: 1
  tasks:
    - name: Send the release and activate it
      mgshuheb.websnap.websnap_push:
        snapshot: production
        dest: "ssh://deploy@{{ inventory_hostname }}/srv/shop"
        activate: true
      delegate_to: localhost

    - name: Smoke test
      ansible.builtin.uri:
        url: "https://{{ inventory_hostname }}/healthz"
      register: health
      ignore_errors: true

    - name: Roll back a host that fails it
      mgshuheb.websnap.websnap_rollback:
        root: /srv/shop
      when: health is failed
```

A repeated push sends nothing and reports no change. To enforce signatures on pushed releases, pin the
receiving side with a forced command in `authorized_keys` (see the repository's SECURITY.md).

## Security

- The modules run websnap with argument lists, never through a shell, and do not run anything a
  snapshot contains.
- Remote retrieval requires HTTPS. `allow_http` exists for local test servers only.
- Pass credentials through the task's `environment` keyword from a vault, not as module options. The
  `follow` role writes them with `no_log`.
- The `install` role downloads over HTTPS and checks the archive against the release's `SHA256SUMS`
  before installing it.

Licensed under Apache-2.0.
