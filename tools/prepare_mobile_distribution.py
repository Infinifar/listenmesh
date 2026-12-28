#!/usr/bin/env python3
"""Prepare versioned Maven and SwiftPM distributions from staged mobile SDKs, offline."""

import argparse
from contextlib import chdir
from hashlib import sha256
from io import BytesIO
import json
from pathlib import Path
import re
import stat
import subprocess
from tempfile import TemporaryDirectory
from xml.etree import ElementTree as ET
from zipfile import ZipFile, ZipInfo

from prepare_release import checksum_manifest, digest
from record_mobile_sdk import ROOT, clean_revision
from stage_github_release import tagged_source
from verify_mobile_sdk import FRAMEWORK, LICENSES, verify_contents


PROJECT = "https://github.com/Infinifar/listenmesh"
GROUP = "io.github.infinifar"
ARTIFACT = "listenmesh-android"
GRADLE = ROOT / "sdk/android/library/build.gradle.kts"


def _stable_version(version):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version):
        raise ValueError("Expected a stable X.Y.Z version")


def _android_dependencies():
    # Only the literal declarations used by the AAR project are supported. Fail
    # closed on DSL changes instead of silently dropping a transitive dependency.
    blocks = re.findall(r"(?ms)^dependencies\s*\{(.*?)^\}", GRADLE.read_text(encoding="utf-8"))
    if len(blocks) != 1:
        raise ValueError("Expected one Android library dependencies block")
    dependencies = {}
    for line in blocks[0].splitlines():
        line = line.partition("//")[0].strip()
        if not line:
            continue
        match = re.fullmatch(
            r'(api|implementation)\("([\w.-]+):([\w.-]+):([0-9]+(?:\.[0-9]+)*)(@aar)?"\)', line)
        if not match:
            raise ValueError(f"Unsupported Gradle dependency declaration: {line}")
        kind, group, artifact, version, aar = match.groups()
        if (group, artifact) in dependencies:
            raise ValueError(f"Duplicate Android dependency: {group}:{artifact}")
        dependencies[group, artifact] = (version, "compile" if kind == "api" else "runtime", bool(aar))
    jna = dependencies.get(("net.java.dev.jna", "jna"))
    if not jna or not jna[2]:
        raise ValueError("The Android SDK requires the JNA AAR")
    return dependencies


def _pom(version, dependencies):
    project = ET.Element("project", xmlns="http://maven.apache.org/POM/4.0.0")
    for field, value in (("modelVersion", "4.0.0"), ("groupId", GROUP), ("artifactId", ARTIFACT),
                         ("version", version), ("packaging", "aar"), ("name", "ListenMesh Android"),
                         ("url", PROJECT)):
        ET.SubElement(project, field).text = value
    licenses = ET.SubElement(project, "licenses")
    for identifier in sorted(LICENSES):
        license_node = ET.SubElement(licenses, "license")
        ET.SubElement(license_node, "name").text = "MIT" if identifier == "LICENSE-MIT" else "Apache-2.0"
        ET.SubElement(license_node, "url").text = f"{PROJECT}/blob/v{version}/{identifier}"
    deps = ET.SubElement(project, "dependencies")
    for (group, artifact), (number, scope, aar) in dependencies.items():
        dep = ET.SubElement(deps, "dependency")
        ET.SubElement(dep, "groupId").text = group
        ET.SubElement(dep, "artifactId").text = artifact
        ET.SubElement(dep, "version").text = number
        if aar:
            ET.SubElement(dep, "type").text = "aar"
        ET.SubElement(dep, "scope").text = scope
    ET.indent(project, space="  ")
    return ET.tostring(project, encoding="utf-8", xml_declaration=True) + b"\n"


def _zip(path, files):
    # Fixed timestamps and Unix modes keep the SwiftPM checksum independent
    # of the host OS, timezone, compression library and extraction directory.
    path.parent.mkdir(parents=True, exist_ok=True)
    with ZipFile(path, "x") as archive:
        for name in sorted(files):
            item = ZipInfo(name)
            item.create_system = 3
            mode = 0o755 if name.endswith(".framework/ListenMesh") else 0o644
            item.external_attr = (stat.S_IFREG | mode) << 16
            archive.writestr(item, files[name])


def _write_tree(root, files):
    root.mkdir(parents=True)
    for name, contents in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(contents)


def _load(archive, platform, version, expected):
    _stable_version(version)
    if archive.is_symlink() or not archive.is_file():
        raise ValueError(f"Expected a regular {platform} SDK archive")
    payload = archive.read_bytes()
    if expected is not None and sha256(payload).hexdigest() != expected:
        raise ValueError(f"Staged {platform} archive SHA-256 mismatch")
    verify_contents(BytesIO(payload), platform, version)
    return payload


def write_maven(archive, output, version, *, expected=None, dependencies=None):
    """Build a pinned-version repository subtree and a portable copy of that subtree."""
    payload = _load(archive, "android", version, expected)
    if dependencies is None:
        dependencies = _android_dependencies()
    stem = f"{GROUP.replace('.', '/')}/{ARTIFACT}/{version}/{ARTIFACT}-{version}"
    files = {stem + ".aar": payload, stem + ".pom": _pom(version, dependencies)}
    for name, contents in list(files.items()):
        files[name + ".sha256"] = (sha256(contents).hexdigest() + "\n").encode("ascii")
    _write_tree(output / "maven", files)
    _zip(output / "release" / f"listenmesh-sdk-android-{version}-maven.zip", files)


def write_swiftpm(archive, output, version, *, expected=None):
    """Keep only the framework at the binary target root and publish the licenses with its manifest."""
    payload = _load(archive, "ios", version, expected)
    binary = output / "release" / f"listenmesh-sdk-ios-{version}.xcframework.zip"
    with ZipFile(BytesIO(payload)) as bundle:
        _zip(binary, {name: bundle.read(name) for name in bundle.namelist()
                      if name.startswith(FRAMEWORK + "/") and not name.endswith("/")})
        files = {name: bundle.read(name) for name in LICENSES}
        template = bundle.read("Package.swift").decode("utf-8")
    local = f'path: "{FRAMEWORK}"'
    if template.count(local) != 1:
        raise ValueError("Expected the local SwiftPM binary target")
    url = f"{PROJECT}/releases/download/v{version}/{binary.name}"
    remote = f'url: "{url}", checksum: "{digest(binary)}"'
    files["Package.swift"] = template.replace(local, remote).encode("utf-8")
    _write_tree(output / "swiftpm", files)
    _zip(output / "release" / f"listenmesh-sdk-ios-{version}-swiftpm.zip", files)


def _unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("Duplicate staged SDK provenance field")
    return fields


def _staged(staged, tag, version):
    # Resolve the tag and tool commit in the same checkout, even when invoked
    # from an unrelated working directory.
    with chdir(ROOT):
        revision, core = tagged_source(tag)
    if core["name"] != "lmp-core" or core["version"] != version:
        raise ValueError("Expected the tag to match the SDK crate version")
    names = {f"listenmesh-sdk-android-{version}.aar", f"listenmesh-sdk-ios-{version}.zip"}
    receipt = "SDK-PROVENANCE.json"
    sums = "SDK-SHA256SUMS"
    entries = list(staged.iterdir())
    if (staged.is_symlink() or {p.name for p in entries} != names | {receipt, sums}
            or any(p.is_symlink() or not p.is_file() for p in entries)):
        raise ValueError("Expected exactly the four regular files produced by stage_mobile_sdk.py")
    contents = (staged / receipt).read_bytes()
    record = json.loads(contents, object_pairs_hook=_unique_fields)
    if (not isinstance(record, dict) or set(record) != {"tag", "source_revision", "tooling_revision", "files"}
            or not isinstance(record["files"], dict) or set(record["files"]) != names
            or any(not isinstance(v, str) or not re.fullmatch(r"[0-9a-f]{64}", v)
                   for v in record["files"].values())):
        raise ValueError("Invalid staged SDK file list")
    if (record.get("tag"), record.get("source_revision"), record.get("tooling_revision")) != (
            tag, revision, clean_revision(ROOT)):
        raise ValueError("Staged SDK tag, source or tooling revision mismatch")
    checksums = {**record["files"], receipt: sha256(contents).hexdigest()}
    if (staged / sums).read_bytes() != checksum_manifest(checksums).encode("ascii"):
        raise ValueError("Invalid staged SDK checksum manifest")
    return record


def prepare(staged, output, tag, *, preview=None):
    """Only a complete, verified handoff produces distribution checksums and provenance."""
    if output.exists() or output.is_symlink():
        raise FileExistsError(f"Choose a new distribution directory: {output}")
    if not preview and output.resolve().is_relative_to(staged.resolve()):
        raise ValueError("Choose an output outside the staging directory")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-dist-", dir=output.parent) as work:
        dest = Path(work) / "dist"
        dest.mkdir()
        if preview:
            writer = {"android": write_maven, "ios": write_swiftpm}[preview]
            writer(staged, dest, tag)
        else:
            if not tag.startswith("v"):
                raise ValueError("Expected a vX.Y.Z release tag")
            version = tag[1:]
            _stable_version(version)
            record = _staged(staged, tag, version)
            for platform, suffix, writer in (("android", ".aar", write_maven), ("ios", ".zip", write_swiftpm)):
                name = f"listenmesh-sdk-{platform}-{version}{suffix}"
                writer(staged / name, dest, version, expected=record["files"][name])
            release = dest / "release"
            files = {asset.name: digest(asset) for asset in release.iterdir()}
            receipt = release / "SDK-DISTRIBUTION.json"
            details = {**record, "distribution": files.copy(), "maven": f"{GROUP}:{ARTIFACT}:{version}"}
            receipt.write_bytes((json.dumps(details, indent=2, sort_keys=True) + "\n").encode("utf-8"))
            files[receipt.name] = digest(receipt)
            (release / "SDK-DISTRIBUTION-SHA256SUMS").write_bytes(checksum_manifest(files).encode("ascii"))
        dest.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path, help="staged SDK directory, or one archive for --preview")
    parser.add_argument("output", type=Path, help="new output directory")
    parser.add_argument("version", help="release tag vX.Y.Z, or X.Y.Z for --preview")
    parser.add_argument("--preview", choices=("android", "ios"), help="exercise a single CI artifact without publishing")
    args = parser.parse_args()
    try:
        prepare(args.input, args.output.absolute(), args.version, preview=args.preview)
    except (OSError, KeyError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"Mobile distribution failed: {error}") from error
    print(f"Prepared {'preview' if args.preview else 'verified distribution'} in {args.output}")


if __name__ == "__main__":
    main()
