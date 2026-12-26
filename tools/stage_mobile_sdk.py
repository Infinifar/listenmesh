#!/usr/bin/env python3
"""Collect tested Android and iOS binaries built from the same release tag."""

import argparse
import json
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory

from prepare_release import checksum_manifest, digest, verified_copy
from record_mobile_sdk import ARCHIVES, ROOT, clean_revision
from stage_github_release import tagged_source
from verify_mobile_sdk import verify_contents


def stage(android, ios, output, tag):
    revision, core = tagged_source(tag)
    version = core["version"]
    if core["name"] != "lmp-core" or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version) or tag != f"v{version}":
        raise ValueError("Expected a stable ListenMesh tag matching the crate version")
    if output.exists() or output.is_symlink():
        raise FileExistsError(f"Choose a new staging directory: {output}")
    tooling = clean_revision(ROOT)
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-mobile-", dir=output.parent) as scratch:
        files = Path(scratch) / "assets"
        files.mkdir()
        checksums = {}
        for platform, source in (("android", android), ("ios", ios)):
            receipt = json.loads((source / "provenance.json").read_text(encoding="utf-8"))
            if not isinstance(receipt, dict) or receipt.get("source_revision") != revision:
                raise ValueError(f"The {platform} SDK was not built from {tag} ({revision})")
            if receipt.get("tooling_revision") != tooling:
                raise ValueError(f"Use the same tooling commit to build and stage the {platform} SDK")
            name = ARCHIVES[platform]
            path, checksum = verified_copy(source / name, source / "SHA256SUMS", files)
            if (receipt.get("platform"), receipt.get("version"), receipt.get("sha256")) != (platform, version, checksum):
                raise ValueError(f"The {platform} SDK does not match its build record")
            verify_contents(path, platform, version)
            asset = f"listenmesh-sdk-{platform}-{version}{path.suffix}"
            path.rename(files / asset)
            checksums[asset] = checksum
        manifest = files / "SDK-PROVENANCE.json"
        details = {"tag": tag, "source_revision": revision, "tooling_revision": tooling, "files": checksums.copy()}
        manifest.write_text(json.dumps(details, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        checksums[manifest.name] = digest(manifest)
        (files / "SDK-SHA256SUMS").write_bytes(checksum_manifest(checksums).encode("ascii"))
        files.rename(output)
    print(f"Staged Android and iOS SDKs for {tag} ({revision}) in {output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("android", type=Path, help="directory from the successful GitLab android-sdk job")
    parser.add_argument("ios", type=Path, help="directory from the successful GitHub iOS SDK application job")
    parser.add_argument("output", type=Path)
    parser.add_argument("tag")
    args = parser.parse_args()
    try:
        stage(args.android, args.ios, args.output.absolute(), args.tag)
    except (OSError, KeyError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"Mobile SDK staging failed: {error}") from error


if __name__ == "__main__":
    main()
