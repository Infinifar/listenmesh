#!/usr/bin/env python3
"""Verify the standalone crate and run its README example as a registry consumer."""

import argparse
from hashlib import file_digest
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import tomllib


ROOT = Path(__file__).resolve().parents[1]
CRATES_IO_INDEX = "https://github.com/rust-lang/crates.io-index"


def unpack(archive, directory, revision):
    prefix = archive.stem
    with tarfile.open(archive, "r:gz") as contents:
        names = set()
        for member in contents:
            path = PurePosixPath(member.name)
            if (path.parts[:1] != (prefix,) or ".." in path.parts
                    or not (member.isfile() or member.isdir()) or path in names):
                raise ValueError(f"Unexpected package entry: {member.name}")
            names.add(path)
        contents.extractall(directory, filter="data")
    package = directory / prefix
    vcs = json.loads((package / ".cargo_vcs_info.json").read_text(encoding="utf-8"))
    if vcs["git"]["sha1"] != revision or vcs["git"].get("dirty"):
        raise ValueError("The package was not built from the expected clean Git commit")
    for name in ("Cargo.lock", "Cargo.toml.orig", "LICENSE-APACHE", "LICENSE-MIT", "README.md", "src/lib.rs"):
        if not (package / name).is_file():
            raise FileNotFoundError(f"The package is missing {name}")
    return package


def run_logged(command, cwd, env, log):
    with log.open("ab") as output:
        result = subprocess.run(command, cwd=cwd, env=env, stdout=output, stderr=subprocess.STDOUT)
    if result.returncode:
        print(log.read_text(encoding="utf-8", errors="replace")[-6000:], file=sys.stderr)
        result.check_returncode()


def registry_index(directory, archive, package, checksum):
    dependencies = []
    for dependency in package["dependencies"]:
        if dependency.get("path") is not None:
            raise ValueError(f"Packaged dependency still uses a source path: {dependency['name']}")
        dependencies.append({
            "name": dependency["rename"] or dependency["name"],
            "package": dependency["name"] if dependency["rename"] else None,
            "req": dependency["req"],
            "features": dependency["features"],
            "optional": dependency["optional"],
            "default_features": dependency["uses_default_features"],
            "target": dependency["target"],
            "kind": dependency["kind"] or "normal",
            "registry": dependency["registry"] or CRATES_IO_INDEX,
        })
    name = package["name"]
    entry = {
        "name": name, "vers": package["version"], "deps": dependencies,
        "cksum": checksum, "features": {}, "features2": package["features"],
        "v": 2, "yanked": False, "rust_version": package["rust_version"],
    }
    index_file = directory / name[:2] / name[2:4] / name
    index_file.parent.mkdir(parents=True)
    index_file.write_text(json.dumps(entry) + "\n", encoding="utf-8")
    config = {"dl": f"{archive.parent.as_uri()}/{{crate}}-{{version}}.crate"}
    (directory / "config.json").write_text(json.dumps(config) + "\n", encoding="utf-8")
    subprocess.run(["git", "init", "-q"], cwd=directory, check=True)
    subprocess.run(["git", "add", "."], cwd=directory, check=True)
    subprocess.run(
        ["git", "-c", "user.name=ListenMesh CI", "-c", "user.email=ci@example.invalid",
         "-c", "commit.gpgsign=false", "commit", "-qm", "Index the candidate crate"],
        cwd=directory, check=True,
    )
    return directory.as_uri()


def registry_consumer(archive, package_dir, package, checksum, msrv, work, report):
    index = registry_index(work / "registry", archive, package, checksum)
    consumer = work / "consumer"
    (consumer / "src").mkdir(parents=True)
    (consumer / ".cargo").mkdir()
    (consumer / ".cargo/config.toml").write_text(
        f'[registries.listenmesh-candidate]\nindex = "{index}"\n', encoding="utf-8",
    )
    (consumer / "Cargo.toml").write_text(
        '[package]\nname = "listenmesh-registry-smoke"\nversion = "0.0.0"\nedition = "2024"\n'
        f'rust-version = "{package["rust_version"]}"\n\n'
        f'[dependencies]\nlmp-core = {{ version = "={package["version"]}", registry = "listenmesh-candidate" }}\n',
        encoding="utf-8",
    )
    readme = (package_dir / "README.md").read_text(encoding="utf-8")
    example = re.search(r"^```rust\n(.*?)^```$", readme, flags=re.MULTILINE | re.DOTALL)
    if not example:
        raise ValueError("The packaged README has no Rust example")
    (consumer / "src/main.rs").write_text(example[1], encoding="utf-8")
    env = {**os.environ, "CARGO_HOME": str(work / "consumer-cargo-home"),
           "CARGO_TARGET_DIR": str(work / "consumer-target")}
    log = report / "registry-consumer.log"
    run_logged(["cargo", f"+{msrv}", "generate-lockfile"], consumer, env, log)
    lock = tomllib.loads((consumer / "Cargo.lock").read_text(encoding="utf-8"))
    dependency, = [entry for entry in lock["package"] if entry["name"] == package["name"]]
    if (dependency["version"], dependency.get("source"), dependency.get("checksum")) != (
        package["version"], f"registry+{index}", checksum,
    ):
        raise ValueError("The registry consumer did not resolve the exact candidate archive")
    run_logged(["cargo", f"+{msrv}", "run", "--locked"], consumer, env, log)
    print(f"Rust {msrv} ran the packaged README example from a fresh Cargo registry cache", flush=True)


def verify(package_dir, output, revision):
    manifest = tomllib.loads((ROOT / "crates/lmp-core/Cargo.toml").read_text(encoding="utf-8"))["package"]
    pinned = tomllib.loads((ROOT / "rust-toolchain.toml").read_text(encoding="utf-8"))["toolchain"]["channel"]
    msrv = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["rust-version"]
    if msrv.count(".") == 1:
        msrv += ".0"
    archive = package_dir / f"{manifest['name']}-{manifest['version']}.crate"
    with archive.open("rb") as data:
        checksum = file_digest(data, "sha256").hexdigest()
    if output.exists():
        raise FileExistsError(f"Output directory already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)

    with (TemporaryDirectory(prefix="listenmesh-core-package-") as scratch,
          TemporaryDirectory(prefix=".lmp-core-results-", dir=output.parent) as staged):
        work = Path(scratch)
        report = Path(staged) / "results"
        report.mkdir()
        package_dir = unpack(archive, work, revision)
        metadata = subprocess.check_output(
            ["cargo", f"+{pinned}", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            cwd=package_dir,
        )
        package, = json.loads(metadata)["packages"]
        if (package["name"], package["version"]) != (manifest["name"], manifest["version"]):
            raise ValueError("Cargo package identity differs from the source manifest")
        for version in dict.fromkeys((pinned, msrv)):
            env = {**os.environ, "CARGO_TARGET_DIR": str(work / f"target-{version}")}
            log = report / f"rust-{version}.log"
            run_logged(["cargo", f"+{version}", "test", "--locked"], package_dir, env, log)
            print(f"Rust {version} passed the unpacked crate tests", flush=True)
        registry_consumer(archive, package_dir, package, checksum, msrv, work, report)
        shutil.copy2(archive, report)
        (report / "SHA256SUMS").write_text(f"{checksum}  {archive.name}\n", encoding="utf-8")
        (report / "source-revision.txt").write_text(revision + "\n", encoding="utf-8")
        report.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package_dir", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("revision")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
        parser.error("The revision must be a full Git commit SHA")
    try:
        verify(args.package_dir.resolve(), args.output.resolve(), args.revision)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(f"lmp-core package verification failed: {error}") from error


if __name__ == "__main__":
    main()
