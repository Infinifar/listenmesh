#!/usr/bin/env python3
"""Bind each tested archive to its SDK sources and the checkout that packaged it."""

import argparse
import json
from pathlib import Path
import subprocess
import tomllib

from prepare_release import checksum_manifest, digest
from verify_mobile_sdk import verify_contents


ROOT = Path(__file__).resolve().parents[1]
ARCHIVES = {"android": "listenmesh.aar", "ios": "listenmesh-ios.zip"}


def clean_revision(root):
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

    if Path(git("rev-parse", "--show-toplevel")).resolve() != root.resolve():
        raise ValueError(f"Expected a separate checkout root at {root}")
    # A nested source checkout is allowed. Stray source files in the actual
    # SDK and packaging trees would make the recorded revision misleading.
    if git("status", "--porcelain", "--untracked-files=no") or git(
        "ls-files", "--others", "--exclude-standard", "--", "crates", "sdk", "tools"
    ):
        raise ValueError(f"Dirty mobile SDK inputs in {root}")
    return git("rev-parse", "--verify", "HEAD")


def record(platform, source, output):
    source_revision = clean_revision(source)
    tooling_revision = clean_revision(ROOT)
    with (source / "crates/lmp-core/Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    archive = output / ARCHIVES[platform]
    verify_contents(archive, platform, version)
    checksum = digest(archive)
    details = {
        "source_revision": source_revision, "tooling_revision": tooling_revision,
        "platform": platform, "version": version, "sha256": checksum,
    }
    (output / "SHA256SUMS").write_bytes(checksum_manifest({archive.name: checksum}).encode("ascii"))
    (output / "provenance.json").write_text(json.dumps(details, indent=2) + "\n", encoding="utf-8")
    print(f"Verified {platform} SDK {version} from {source_revision} using tools at {tooling_revision}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=ARCHIVES)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        record(args.platform, args.source, args.output)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"Cannot record mobile SDK: {error}") from error
