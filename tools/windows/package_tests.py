#!/usr/bin/env python3
"""Package the Cargo MSVC test executables with their native test runner."""

import argparse
from hashlib import file_digest
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile


ROOT = Path(__file__).resolve().parents[2]
COMMANDS = {"lmp.exe", "lmp-conformance.exe"}


def package(artifacts, output, revision):
    files = {name: ROOT / name for name in ("LICENSE-APACHE", "LICENSE-MIT")}
    files["run-tests.ps1"] = Path(__file__).with_name("run_tests.ps1")
    suites = {}
    with artifacts.open(encoding="utf-8") as messages:
        for line in messages:
            artifact = json.loads(line)
            executable = artifact.get("executable")
            if artifact.get("reason") != "compiler-artifact" or not executable:
                continue
            binary = Path(executable)
            is_test = artifact["profile"]["test"]
            if not is_test and binary.name not in COMMANDS:
                continue
            if binary.suffix != ".exe":
                raise ValueError(f"Cargo did not produce a Windows executable: {binary}")

            name = f"bin/{binary.name}"
            if name in files and files[name] != binary:
                raise ValueError(f"Duplicate executable name: {binary.name}")
            files[name] = binary
            if is_test:
                manifest = Path(artifact["manifest_path"]).relative_to(ROOT)
                working_directory = f"source/{manifest.parent.as_posix()}"
                files[f"source/{manifest.as_posix()}"] = ROOT / manifest
                suites[name] = {"executable": name, "working_directory": working_directory}

    if not suites or not {f"bin/{name}" for name in COMMANDS} <= files.keys():
        raise ValueError("Cargo artifacts must include the workspace tests and both CLI executables")
    for name in ("v0.hex", "v0.json", "v0.schema.json"):
        fixture = f"crates/lmp-conformance/vectors/{name}"
        files[f"source/{fixture}"] = ROOT / fixture

    manifest = {"revision": revision, "files": {}, "suites": [suites[name] for name in sorted(suites)]}
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".windows-tests-", dir=output.parent) as temp:
        staged = Path(temp) / output.name
        with ZipFile(staged, "w", ZIP_DEFLATED, compresslevel=3) as archive:
            for name, path in sorted(files.items()):
                with path.open("rb") as file:
                    manifest["files"][name] = file_digest(file, "sha256").hexdigest()
                archive.write(path, name)
            archive.writestr("manifest.json", json.dumps(manifest, indent=2) + "\n")
        staged.replace(output)
    print(f"Packaged {len(suites)} Windows test executables for {revision}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifacts", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("revision")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
        parser.error("The revision must be a full Git commit SHA")
    try:
        package(args.artifacts, args.output, args.revision)
    except (OSError, ValueError) as error:
        raise SystemExit(f"Windows test packaging failed: {error}") from error


if __name__ == "__main__":
    main()
