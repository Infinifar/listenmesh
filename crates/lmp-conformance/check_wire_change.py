#!/usr/bin/env python3
"""Require a protocol specification update when wire contracts change."""

import argparse
import json
import subprocess

from validate import parse_hex


VECTORS = "crates/lmp-conformance/vectors"
OLD_HEX = "crates/lmp-core/tests/golden/v0.hex"
QUIC_VECTORS = "crates/lmp-quic/tests/golden"
SPEC = "docs/protocol.md"


def git(*args):
    return subprocess.check_output(["git", *args], text=True, encoding="utf-8")


def commit(ref):
    return git("rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}").strip()


def at(revision, path):
    if not git("ls-tree", "--name-only", revision, "--", path):
        return None
    return git("show", f"{revision}:{path}")


def fixtures(revision):
    hex_file = at(revision, f"{VECTORS}/v0.hex")
    if hex_file is None:
        hex_file = at(revision, OLD_HEX)
    manifest = json.loads(at(revision, f"{VECTORS}/v0.json") or "{}")
    descriptions = {
        **manifest.get("accepted", {}),
        **manifest.get("rejected", {}),
    }
    return parse_hex(hex_file or ""), descriptions


def quic_fixtures(revision):
    fixtures = {}
    for path in git("ls-tree", "-r", "--name-only", revision, "--", QUIC_VECTORS).splitlines():
        if path.endswith(".hex"):
            text = at(revision, path) or ""
            fixtures[path] = bytes.fromhex("\n".join(
                line for line in text.splitlines() if not line.lstrip().startswith("#")
            ))
    return fixtures


def problems(base, head):
    base_layout = at(base, f"{VECTORS}/v0.schema.json")
    head_layout = at(head, f"{VECTORS}/v0.schema.json")
    contract_changed = base_layout is not None and json.loads(base_layout) != json.loads(head_layout or "null")
    old_bytes, old_descriptions = fixtures(base)
    new_bytes, new_descriptions = fixtures(head)

    if contract_changed and old_bytes == new_bytes and old_descriptions == new_descriptions:
        yield "the wire layout or validation changed; update the vectors to cover the change"
    existing_vectors_changed = any(new_bytes.get(case) != data for case, data in old_bytes.items()) or any(
        new_descriptions.get(case) != value for case, value in old_descriptions.items()
    )
    new_quic = quic_fixtures(head)
    binding_changed = any(new_quic.get(name) != data for name, data in quic_fixtures(base).items())
    if contract_changed or existing_vectors_changed or binding_changed:
        old_spec = (at(base, SPEC) or "").split()
        new_spec = (at(head, SPEC) or "").split()
        if not new_spec or old_spec == new_spec:
            yield f"the wire contract changed; update {SPEC} in the same change"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base")
    parser.add_argument("head", nargs="?", default="HEAD")
    args = parser.parse_args()
    violations = list(problems(commit(args.base), commit(args.head)))
    if violations:
        raise SystemExit("\n".join(violations))
    print("Wire artifacts and protocol specification are consistent across the change")
