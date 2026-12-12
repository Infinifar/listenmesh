#!/usr/bin/env python3
"""Stage a GitLab release candidate for an existing local Git tag."""

import argparse
import json
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import tomllib
from zipfile import BadZipFile, ZipFile

from package_cli import WINDOWS, cli_prefix
from prepare_release import (
    CLI_ARCHIVES, checksum_manifest, digest, verify_cli, verify_crate, verify_windows_receipt,
)


CANDIDATE_DIR = "target/listenmesh-release-candidate/"
MANIFEST = "release-manifest.json"
CHECKSUMS = "SHA256SUMS"


def tagged_source(tag):
    ref = f"refs/tags/{tag}"
    try:
        subprocess.run(["git", "check-ref-format", ref], capture_output=True, check=True)
        revision = subprocess.check_output(
            ["git", "rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}"],
            text=True, stderr=subprocess.PIPE,
        ).strip()
    except subprocess.CalledProcessError:
        raise ValueError(f"Cannot resolve Git tag {tag!r}") from None
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("The Git tag must resolve to a 40-character commit SHA")
    try:
        manifest = subprocess.check_output(
            ["git", "show", f"{revision}:crates/lmp-core/Cargo.toml"], text=True, stderr=subprocess.PIPE,
        )
    except subprocess.CalledProcessError:
        raise ValueError(f"Git tag {tag!r} does not contain the lmp-core manifest") from None
    return revision, tomllib.loads(manifest)["package"]


def copy_candidate(bundle, staged, filenames):
    members = bundle.infolist()
    entries = {member.filename: member for member in members}
    unique = len(entries) == len(members)
    expected = {CANDIDATE_DIR + name for name in filenames}
    folder = entries.pop(CANDIDATE_DIR, None)
    if (not unique or entries.keys() != expected
            or (folder is not None and not folder.is_dir())
            or any(entry.is_dir() or stat.S_IFMT(entry.external_attr >> 16) not in (0, stat.S_IFREG)
                   for entry in entries.values())):
        raise ValueError("Unexpected GitLab archive members")
    for name in filenames:
        with bundle.open(entries[CANDIDATE_DIR + name]) as source, (staged / name).open("xb") as dest:
            shutil.copyfileobj(source, dest)


def stage(artifact, output, tag):
    if output.exists() or output.is_symlink():
        raise FileExistsError(f"Output directory {output} already exists")
    revision, core = tagged_source(tag)
    version = core["version"]
    if core["name"] != "lmp-core" or not isinstance(version, str) or not re.fullmatch(r"[0-9][0-9A-Za-z.+-]*", version):
        raise ValueError("The tag does not contain a valid lmp-core package identity")
    cli = [(target, cli_prefix(revision, target), extension)
           for target, _, extension in CLI_ARCHIVES]
    crate = f"lmp-core-{version}.crate"
    archives = [prefix + extension for _, prefix, extension in cli] + [crate]

    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-handoff-", dir=output.parent) as scratch:
        work = Path(scratch)
        staged = work / "candidate"
        staged.mkdir()
        with ZipFile(artifact) as bundle:
            manifest = json.loads(bundle.read(CANDIDATE_DIR + MANIFEST))
            if (manifest["revision"], manifest["version"]) != (revision, version):
                raise ValueError("The candidate revision does not match the tag or its crate version")
            if tag != f"v{version}":
                raise ValueError("The release tag does not match the packaged version")
            copy_candidate(bundle, staged, [*archives, MANIFEST, CHECKSUMS])

        checksums = {name: digest(staged / name) for name in archives}
        if (manifest["files"] != checksums or (staged / CHECKSUMS).read_text(encoding="ascii")
                != checksum_manifest({**checksums, MANIFEST: digest(staged / MANIFEST)})):
            raise ValueError("Candidate SHA-256 checksums do not match")
        for target, prefix, extension in cli:
            archive = staged / (prefix + extension)
            files = verify_cli(archive, prefix, target, revision)
            if target == WINDOWS:
                verify_windows_receipt(manifest["windows_native"], archive, checksums[archive.name], files["lmp.exe"])
        verify_crate(staged / crate, work, revision, core)
        staged.rename(output)
    print(f"Staged {tag} ({revision}) in {output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("tag")
    args = parser.parse_args()
    try:
        stage(args.artifact.resolve(), args.output.absolute(), args.tag)
    except (OSError, ValueError, KeyError, TypeError, EOFError, tarfile.TarError, BadZipFile) as error:
        raise SystemExit(f"GitHub release staging failed. {error}") from None


if __name__ == "__main__":
    main()
