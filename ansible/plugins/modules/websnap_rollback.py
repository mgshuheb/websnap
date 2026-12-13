#!/usr/bin/python
# Copyright Mo Shuheb
# Licensed under the Apache License, Version 2.0

from __future__ import annotations

DOCUMENTATION = r"""
module: websnap_rollback
short_description: Make a retained snapshot the current release of a release root
description:
  - Without O(snapshot), activates the release that was current before the current one.
  - With O(snapshot), activates that retained snapshot, and does nothing if it is already current.
  - Activation is an atomic rename; kept release directories are reused, so rollback is instant.
version_added: 0.1.0
author: Mo Shuheb (@mgshuheb)
options:
  root:
    description: The release root.
    type: path
    required: true
  snapshot:
    description: Reference, identity or identity prefix of a snapshot retained in C(<root>/store).
    type: str
  keep_releases:
    description: Release directories to keep, the current one included.
    type: int
    default: 3
  hooks:
    description:
      - Hooks file of commands to run before and after the activation, read on the managed host.
      - See the websnap README. A failed hook fails the task.
    type: path
  executable:
    description: Path to the websnap binary. Defaults to C(websnap) on the C(PATH).
    type: path
attributes:
  check_mode:
    description: Can run in check mode and return changed status prediction without modifying target.
    support: full
  diff_mode:
    description: Will return details on what has changed when in diff mode.
    support: none
requirements:
  - websnap on the host that runs the module.
"""

EXAMPLES = r"""
- name: Roll back to the previous release
  mgshuheb.websnap.websnap_rollback:
    root: /srv/shop

- name: Pin a known-good release
  mgshuheb.websnap.websnap_rollback:
    root: /srv/shop
    snapshot: b3:4f1c9a2e
"""

RETURN = r"""
snapshot:
  description: The current release afterwards (or that would be, in check mode).
  returned: success
  type: str
previous:
  description: The release that was current before.
  returned: success
  type: str
"""

import os

from ansible.module_utils.basic import AnsibleModule

from ansible_collections.mgshuheb.websnap.plugins.module_utils.websnap import (
    current_release,
    run_websnap,
)


def main():
    module = AnsibleModule(
        argument_spec=dict(
            root=dict(type="path", required=True),
            snapshot=dict(type="str"),
            keep_releases=dict(type="int", default=3),
            hooks=dict(type="path"),
            executable=dict(type="path"),
        ),
        supports_check_mode=True,
    )
    p = module.params
    root = p["root"]
    current = current_release(root)
    if p["snapshot"]:
        store = os.path.join(root, "store")
        target = run_websnap(module, ["inspect", p["snapshot"]], store=store)["descriptor"]["snapshot"]
    else:
        target = current_release(root, "previous")
        if target is None:
            module.fail_json(msg="%s has no previously activated release" % root)
    if target == current:
        module.exit_json(changed=False, snapshot=current, previous=current)
    if module.check_mode:
        module.exit_json(changed=True, snapshot=target, previous=current)
    args = ["rollback", "--root", root, "--keep-releases", str(p["keep_releases"])]
    if p["hooks"]:
        args += ["--hooks", p["hooks"]]
    r = run_websnap(module, args + [target])
    module.exit_json(changed=True, snapshot=r["snapshot"], previous=r.get("previous") or current)


if __name__ == "__main__":
    main()
