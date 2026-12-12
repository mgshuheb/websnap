# Copyright Mo Shuheb
# Licensed under the Apache License, Version 2.0

from __future__ import annotations


class ModuleDocFragment:
    DOCUMENTATION = r"""
options:
  executable:
    description: Path to the websnap binary. Defaults to C(websnap) on the C(PATH).
    type: path
  allow_http:
    description: Allow plain C(http://) endpoints. Local development only.
    type: bool
    default: false
notes:
  - Credentials for object storage are read from the environment (C(AWS_*), C(AZURE_STORAGE_SAS_TOKEN)).
    Set them with the task's C(environment) keyword, from a vault.
requirements:
  - websnap on the host that runs the module.
"""

    TRUST = r"""
options:
  trusted_keys:
    description:
      - Public keys (C(ed25519:<hex>)), or files containing one, that releases may be signed with.
    type: list
    elements: str
    default: []
  require_signature:
    description: Fail unless the release is signed by one of O(trusted_keys).
    type: bool
    default: false
"""
