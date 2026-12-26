#!/usr/bin/env python3
"""Collect tested Android and iOS binaries built from the same release tag."""

import argparse
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from zipfile import BadZipFile, ZipFile

from prepare_release import checksum_manifest, verified_copy
from stage_github_release import tagged_source


def verify_contents(path, platform):
    if platform == "android":
        required = {"classes.jar", "AndroidManifest.xml", "proguard.txt",
                    "jni/arm64-v8a/liblmp_ffi.so", "jni/x86_64/liblmp_ffi.so"}
    else:
        required = {"Package.swift", "LICENSE-APACHE", "LICENSE-MIT", "ListenMesh.xcframework/Info.plist"}
        for variant in ("", "-simulator"):
            framework = f"ListenMesh.xcframework/ios-arm64{variant}/ListenMesh.framework"
            required.add(f"{framework}/ListenMesh")
            required.add(f"{framework}/Modules/ListenMesh.swiftmodule/arm64-apple-ios{variant}.swiftinterface")
    with ZipFile(path) as bundle:
        names = bundle.namelist()
        if len(names) != len(set(names)) or any(
            name.startswith("/") or ".." in name.split("/") or "\\" in name or
            (name.endswith((".swift", ".kt")) and name != "Package.swift") for name in names
        ):
            raise ValueError(f"Unexpected {platform} archive contents")
        for name in sorted(required):
            if name not in names or not bundle.getinfo(name).file_size:
                raise ValueError(f"Missing or empty entry in {platform} SDK: {name}")


def stage(android, ios, output, tag):
    revision, core = tagged_source(tag)
    version = core["version"]
    if core["name"] != "lmp-core" or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version) or tag != f"v{version}":
        raise ValueError("Expected a stable ListenMesh tag matching the crate version")
    if output.exists() or output.is_symlink():
        raise FileExistsError(f"Choose a new staging directory: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-mobile-", dir=output.parent) as scratch:
        files = Path(scratch) / "assets"
        files.mkdir()
        checksums = {}
        for platform, source, name in (("android", android, "listenmesh.aar"), ("ios", ios, "listenmesh-ios.zip")):
            if (source / "revision").read_text(encoding="ascii").strip() != revision:
                raise ValueError(f"The {platform} SDK was not built from {tag} ({revision})")
            path, checksum = verified_copy(source / name, source / "SHA256SUMS", files)
            verify_contents(path, platform)
            asset = f"listenmesh-sdk-{platform}-{version}{path.suffix}"
            path.rename(files / asset)
            checksums[asset] = checksum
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
    except (OSError, KeyError, TypeError, ValueError, BadZipFile) as error:
        raise SystemExit(f"Mobile SDK staging failed: {error}") from error


if __name__ == "__main__":
    main()
