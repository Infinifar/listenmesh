#!/usr/bin/env python3
"""Stage the verified CLI and lmp-core artifacts from one GitLab pipeline."""

import argparse
from contextlib import ExitStack
from hashlib import file_digest
import json
from pathlib import Path
import re
import shutil
import stat
import tarfile
from tempfile import TemporaryDirectory
import tomllib
from zipfile import BadZipFile, ZipFile

from package_cli import LICENSES, LINUX, PROGRAMS, ROOT, WINDOWS
from verify_lmp_core_package import unpack


CLI_ARCHIVES = (
    (LINUX, "listenmesh-cli-linux", ".tar.gz"),
    (WINDOWS, "listenmesh-cli-windows", ".zip"),
)
REQUIRED_WINDOWS_SCENARIOS = {
    "a_killed_server_recovers_within_its_revision_window",
    "rooms_recover_after_a_node_crash_and_move_to_the_new_owner",
}


def digest(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def checksum_manifest(checksums):
    return "".join(f"{checksums[name]}  {name}\n" for name in sorted(checksums))


def verified_copy(source, checksum, destination):
    path = destination / source.name
    shutil.copyfile(source, path)
    sha256 = digest(path)
    if checksum.read_text(encoding="ascii") != f"{sha256}  {source.name}\n":
        raise ValueError(f"Archive SHA-256 mismatch for {source.name}")
    return path, sha256


def verify_cli(path, prefix, target, revision):
    files = (*PROGRAMS[target], *LICENSES)
    expected = {f"{prefix}/{name}" for name in (*files, "manifest.json")}
    with ExitStack() as stack:
        if target == LINUX:
            bundle = stack.enter_context(tarfile.open(path, "r:gz"))
            entries = bundle.getmembers()
            names = [entry.name for entry in entries if entry.isfile()]
            open_member = bundle.extractfile
        else:
            bundle = stack.enter_context(ZipFile(path))
            entries = bundle.infolist()
            names = [entry.filename for entry in entries
                     if not entry.is_dir() and not stat.S_ISLNK(entry.external_attr >> 16)]
            open_member = bundle.open
        if len(entries) != len(expected) or set(names) != expected:
            raise ValueError(f"Unexpected CLI archive members in {path.name}")
        with open_member(f"{prefix}/manifest.json") as stream:
            manifest = json.load(stream)
        checksums = {}
        for name in files:
            with open_member(f"{prefix}/{name}") as stream:
                checksums[name] = file_digest(stream, "sha256").hexdigest()
    if manifest != {"revision": revision, "target": target, "files": checksums}:
        raise ValueError(f"CLI archive manifest does not match {path.name}")
    return checksums


def verify_windows_receipt(receipt, archive, archive_hash, executable_hash):
    if (not isinstance(receipt["windows_version"], str) or not receipt["windows_version"]
            or type(receipt["passed"]) is not int or receipt["passed"] <= 0
            or (receipt["archive"], receipt["archive_sha256"], receipt["executable_sha256"], receipt["target"])
            != (archive.name, archive_hash, executable_hash, WINDOWS)
            or not REQUIRED_WINDOWS_SCENARIOS.issubset(receipt["passed_scenarios"])):
        raise ValueError("Windows native results do not match the release archive and recovery checks")


def verify_windows_results(path, revision, archive, archive_hash, executable_hash):
    results = json.loads(path.read_text(encoding="utf-8-sig"))
    release = results["release_cli"]
    suites = results["suites"]
    passed = sum(suite["passed"] for suite in suites)
    reported = results["passed"]
    if (results["revision"] != revision
            or type(reported) not in (int, float)
            or reported != passed
            or any(suite["exit_code"] or suite["failed"] or type(suite["passed"]) is not int
                   or suite["passed"] < 0 for suite in suites)):
        raise ValueError("Windows native results do not match the release archive and recovery checks")
    receipt = {
        "windows_version": results["windows_version"],
        "passed": passed,
        "archive": release["archive"],
        "archive_sha256": release["archive_sha256"],
        "executable_sha256": release["executable_sha256"],
        "target": release["target"],
        "passed_scenarios": release["passed_scenarios"],
    }
    verify_windows_receipt(receipt, archive, archive_hash, executable_hash)
    return receipt


def verify_crate(crate, work, revision, core):
    unpacked = unpack(crate, work, revision)
    package = tomllib.loads((unpacked / "Cargo.toml").read_text(encoding="utf-8"))["package"]
    if (package["name"], package["version"]) != (core["name"], core["version"]):
        raise ValueError("Packaged crate identity does not match the source manifest")


def prepare(target_dir, output, revision):
    if output.exists():
        raise FileExistsError(f"Output directory already exists: {output}")
    core = tomllib.loads((ROOT / "crates/lmp-core/Cargo.toml").read_text(encoding="utf-8"))["package"]
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-release-", dir=output.parent) as scratch:
        work = Path(scratch)
        staged = work / "candidate"
        staged.mkdir()
        checksums = {}
        for target, folder, extension in CLI_ARCHIVES:
            prefix = f"listenmesh-cli-{revision[:12]}-{target}"
            source = target_dir / folder / (prefix + extension)
            archive, checksum = verified_copy(source, source.with_name(source.name + ".sha256"), staged)
            files = verify_cli(archive, prefix, target, revision)
            checksums[archive.name] = checksum
            if target == WINDOWS:
                windows = verify_windows_results(target_dir / "listenmesh-windows-results/summary.json",
                                                 revision, archive, checksum, files["lmp.exe"])

        directory = target_dir / "listenmesh-lmp-core"
        if (directory / "source-revision.txt").read_text(encoding="ascii").strip() != revision:
            raise ValueError("lmp-core package source revision does not match")
        source = directory / f"{core['name']}-{core['version']}.crate"
        crate, checksum = verified_copy(source, directory / "SHA256SUMS", staged)
        verify_crate(crate, work, revision, core)
        checksums[crate.name] = checksum

        manifest = {"revision": revision, "version": core["version"], "files": checksums, "windows_native": windows}
        manifest_path = staged / "release-manifest.json"
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        checksums[manifest_path.name] = digest(manifest_path)
        (staged / "SHA256SUMS").write_text(checksum_manifest(checksums), encoding="ascii")
        staged.rename(output)
    print(f"Staged {core['name']} {core['version']} and both CLI archives from {revision}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target_dir", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("revision")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
        parser.error("The revision must be a full Git commit SHA")
    try:
        prepare(args.target_dir.resolve(), args.output.resolve(), args.revision)
    except (OSError, ValueError, KeyError, TypeError, EOFError, tarfile.TarError, BadZipFile) as error:
        raise SystemExit(f"Release candidate verification failed: {error}") from None


if __name__ == "__main__":
    main()
