#!/usr/bin/env python3
"""Verify the repository's wire vectors with an independent Python codec."""

import json
from pathlib import Path

from codec import Codec, WireError


def parse_hex(text):
    wire = {}
    for line in text.splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            name, payload = line.split()
            if name in wire:
                raise AssertionError(f"duplicate fixture {name}")
            wire[name] = bytes.fromhex(payload)
    return wire


def validate(vectors):
    descriptions = json.loads((vectors / "v0.json").read_text(encoding="utf-8"))
    codec = Codec(json.loads((vectors / "v0.schema.json").read_text(encoding="utf-8")))
    wire = parse_hex((vectors / "v0.hex").read_text(encoding="utf-8"))
    accepted, rejected = descriptions["accepted"], descriptions["rejected"]
    if set(wire) != accepted.keys() | rejected.keys() or accepted.keys() & rejected.keys():
        raise AssertionError("the hex vectors and JSON descriptions must describe the same cases")

    for name, value in accepted.items():
        direction = name.split(".", 1)[0]
        if codec.encode(direction, value) != wire[name]:
            raise AssertionError(f"{name} did not encode to the canonical bytes")
        if codec.decode(direction, wire[name]) != value:
            raise AssertionError(f"{name} decoded to a different envelope")
    for name, reason in rejected.items():
        direction = name.split(".", 1)[0]
        try:
            codec.decode(direction, wire[name])
        except WireError as error:
            if error.reason != reason:
                raise AssertionError(f"{name} raised {error.reason}, expected {reason}") from error
        else:
            raise AssertionError(f"{name} should be rejected as {reason}")
    return len(accepted), len(rejected)


if __name__ == "__main__":
    accepted, rejected = validate(Path(__file__).resolve().parent / "vectors")
    print(f"Python codec matched {accepted} byte-exact vectors and {rejected} rejection cases")
