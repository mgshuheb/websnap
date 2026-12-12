#!/usr/bin/python
# Copyright Mo Shuheb
# Licensed under the Apache License, Version 2.0

from __future__ import annotations

DOCUMENTATION = r"""
module: websnap_push
short_description: Send a snapshot to a release root or bucket, transferring only what is missing
description:
  - Sends a snapshot from the local content store to a release root (a directory or C(ssh://host/path))
    or a bucket (C(s3://), C(gs://), C(azure://)), and optionally activates it.
  - Usually run on the control node with C(delegate_to), once per target host.
  - Reports a change only when content was sent or the destination's current release changed.
version_added: 0.1.0
author: Mo Shuheb (@mgshuheb)
extends_documentation_fragment:
  - mgshuheb.websnap.common
options:
  snapshot:
    description: Reference, identity or identity prefix of a snapshot in the store.
    type: str
    required: true
  dest:
    description: Release root (directory or C(ssh://[user@]host[:port]/path)) or bucket.
    type: str
    required: true
  activate:
    description: Make the snapshot the destination's current release. Release roots only.
    type: bool
    default: false
  name:
    description: Reference to set at the destination. Defaults to O(snapshot) when it is a reference.
    type: str
  store:
    description: Content store holding the snapshot. Defaults to C($WEBSNAP_STORE), then the user cache directory.
    type: path
attributes:
  check_mode:
    description: Cannot run in check mode; it would have to send content to know the outcome.
    support: none
  diff_mode:
    description: Will return details on what has changed when in diff mode.
    support: none
notes:
  - Signature checks are enforced by the receiving side; pin them there with a forced command (see SECURITY.md).
"""

EXAMPLES = r"""
- name: Push the release to every web server and activate it
  mgshuheb.websnap.websnap_push:
    snapshot: production
    dest: "ssh://deploy@{{ inventory_hostname }}/srv/shop"
    activate: true
  delegate_to: localhost

- name: Publish to a bucket once
  mgshuheb.websnap.websnap_push:
    snapshot: production
    dest: s3://releases/shop
  delegate_to: localhost
  run_once: true
"""

RETURN = r"""
snapshot:
  description: The snapshot sent.
  returned: success
  type: str
previous:
  description: With O(activate), the release that was current before.
  returned: when activated
  type: str
payload_bytes:
  description: Object bytes sent.
  returned: success
  type: int
reused_bytes:
  description: Bytes the destination already had.
  returned: success
  type: int
"""

from ansible.module_utils.basic import AnsibleModule

from ansible_collections.mgshuheb.websnap.plugins.module_utils.websnap import (
    COMMON_ARGS,
    run_websnap,
)


def main():
    module = AnsibleModule(
        argument_spec=dict(
            snapshot=dict(type="str", required=True),
            dest=dict(type="str", required=True),
            activate=dict(type="bool", default=False),
            name=dict(type="str"),
            store=dict(type="path"),
            **COMMON_ARGS,
        ),
        supports_check_mode=False,
    )
    p = module.params
    args = ["push", p["snapshot"], p["dest"]]
    if p["activate"]:
        args.append("--activate")
    if p["name"]:
        args += ["--name", p["name"]]
    if p["allow_http"]:
        args.append("--allow-http")
    r = run_websnap(module, args, store=p["store"])
    switched = bool(r.get("activated")) and r.get("previous") != r.get("snapshot")
    result = dict(
        changed=not r.get("up_to_date", False) or switched,
        snapshot=r.get("snapshot"),
        payload_bytes=r.get("payload_bytes", 0),
        reused_bytes=r.get("reused_bytes", 0),
    )
    if r.get("activated") and r.get("previous"):
        result["previous"] = r["previous"]
    module.exit_json(**result)


if __name__ == "__main__":
    main()
