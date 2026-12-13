#!/usr/bin/python
# Copyright Mo Shuheb
# Licensed under the Apache License, Version 2.0

from __future__ import annotations

DOCUMENTATION = r"""
module: websnap_sync
short_description: Keep a release root at the snapshot a bucket reference names
description:
  - Fetches only the objects the release root lacks from object storage or a web server,
    verifies them and activates the snapshot atomically.
  - Does nothing when the release root already serves the snapshot, so it is idempotent.
  - In check mode, reads only the descriptor and reports whether the release would change.
version_added: 0.1.0
author: Mo Shuheb (@mgshuheb)
extends_documentation_fragment:
  - mgshuheb.websnap.common
  - mgshuheb.websnap.common.TRUST
options:
  source:
    description:
      - Bucket (C(s3://bucket/prefix), C(gs://bucket/prefix), C(azure://account/container/prefix))
        or descriptor URL (C(https://host/prefix/refs/NAME.snap.json)).
    type: str
    required: true
  ref:
    description:
      - For a bucket, the reference name or snapshot identity to serve.
      - For a URL, an identity the snapshot must match.
    type: str
  root:
    description: Release root to keep up to date. Its content store is C(<root>/store).
    type: path
    required: true
  keep_releases:
    description: Release directories to keep, the current one included.
    type: int
    default: 3
  hooks:
    description:
      - Hooks file of commands to run before and after the activation, read on the managed host.
      - See the websnap README. A failed hook fails the task.
    type: path
attributes:
  check_mode:
    description: Can run in check mode and return changed status prediction without modifying target.
    support: full
  diff_mode:
    description: Will return details on what has changed when in diff mode.
    support: none
"""

EXAMPLES = r"""
- name: Serve the production release from S3
  mgshuheb.websnap.websnap_sync:
    source: s3://releases/shop
    ref: production
    root: /srv/shop
    trusted_keys: [ed25519:0f3a...]
    require_signature: true
  environment:
    AWS_ACCESS_KEY_ID: "{{ vault_aws_access_key_id }}"
    AWS_SECRET_ACCESS_KEY: "{{ vault_aws_secret_access_key }}"
    AWS_REGION: eu-west-1
  notify: Restart shop

- name: Serve a release published behind a CDN
  mgshuheb.websnap.websnap_sync:
    source: https://cdn.example.com/shop/refs/production.snap.json
    root: /srv/shop
    trusted_keys: [/etc/websnap/release.pub]
    require_signature: true
"""

RETURN = r"""
snapshot:
  description: The snapshot the release root serves (or would serve, in check mode).
  returned: success
  type: str
  sample: b3:4f1c...
previous:
  description: The release that was current before this one, when it changed.
  returned: changed and not in check mode
  type: str
fetched_bytes:
  description: Bytes downloaded.
  returned: success
  type: int
reused_bytes:
  description: Bytes of the release that were already present.
  returned: success
  type: int
"""

from ansible.module_utils.basic import AnsibleModule

from ansible_collections.mgshuheb.websnap.plugins.module_utils.websnap import (
    COMMON_ARGS,
    TRUST_ARGS,
    run_websnap,
    trust_args,
)


def main():
    module = AnsibleModule(
        argument_spec=dict(
            source=dict(type="str", required=True),
            ref=dict(type="str"),
            root=dict(type="path", required=True),
            keep_releases=dict(type="int", default=3),
            hooks=dict(type="path"),
            **COMMON_ARGS,
            **TRUST_ARGS,
        ),
        supports_check_mode=True,
    )
    p = module.params
    if p["keep_releases"] < 1:
        module.fail_json(msg="keep_releases must be at least 1")
    args = ["sync", p["source"]]
    if p["ref"]:
        args.append(p["ref"])
    args += ["--root", p["root"], "--keep-releases", str(p["keep_releases"])]
    args += trust_args(p)
    if p["hooks"]:
        args += ["--hooks", p["hooks"]]
    if p["allow_http"]:
        args.append("--allow-http")
    if module.check_mode:
        args.append("--dry-run")

    r = run_websnap(module, args)
    result = dict(changed=bool(r.get("changed")), snapshot=r.get("snapshot"), fetched_bytes=0, reused_bytes=0)
    fetched = r.get("fetched") or {}
    if fetched:
        result["fetched_bytes"] = fetched.get("payload_bytes", 0) + fetched.get("manifest_bytes", 0)
        result["reused_bytes"] = fetched.get("reused_bytes", 0)
    activated = r.get("activated") or {}
    if activated.get("previous"):
        result["previous"] = activated["previous"]
    module.exit_json(**result)


if __name__ == "__main__":
    main()
