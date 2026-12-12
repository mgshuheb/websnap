# Copyright Mo Shuheb
# Licensed under the Apache License, Version 2.0

"""Shared helpers for the websnap modules: running the CLI and reading
release roots. Commands are always passed as argument lists, never through
a shell."""

from __future__ import annotations

import json
import os

COMMON_ARGS = dict(
    executable=dict(type="path"),
    allow_http=dict(type="bool", default=False),
)

TRUST_ARGS = dict(
    trusted_keys=dict(type="list", elements="str", default=[], no_log=False),
    require_signature=dict(type="bool", default=False),
)


def trust_args(params):
    args = []
    for key in params.get("trusted_keys") or []:
        args += ["--trusted-key", key]
    if params.get("require_signature"):
        args.append("--require-signature")
    return args


def run_websnap(module, args, store=None):
    """Runs websnap with --json and returns its JSON result, failing the
    task with websnap's own error message otherwise."""
    exe = module.params.get("executable") or module.get_bin_path("websnap", required=True)
    cmd = [exe, "--json"]
    if store:
        cmd += ["--store", store]
    cmd += args
    rc, out, err = module.run_command(cmd)
    result = None
    for line in reversed(out.splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                result = json.loads(line)
            except ValueError:
                continue
            break
    if rc != 0 or result is None or "error" in result:
        error = (result or {}).get("error") or {}
        module.fail_json(
            msg=error.get("message") or err.strip() or out.strip() or "websnap exited with %d" % rc,
            kind=error.get("kind"),
            transient=error.get("transient"),
            rc=rc,
            stderr=err,
        )
    return result


def current_release(root, link="current"):
    """The snapshot identity a release root's current (or previous) link
    names, or None."""
    try:
        target = os.readlink(os.path.join(root, link))
    except OSError:
        return None
    name = os.path.basename(target.rstrip("/"))
    return "b3:" + name if name else None
