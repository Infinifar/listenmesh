#!/usr/bin/env python3
"""Package the native CLI from a GitLab release build."""

import argparse
import gzip
from hashlib import file_digest, sha256
import io
import json
from pathlib import Path
import re
import tarfile
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo


ROOT = Path(__file__).resolve().parents[1]
LINUX = "x86_64-unknown-linux-gnu"
WINDOWS = "x86_64-pc-windows-msvc"
PLATFORMS = {LINUX: "x86_64-linux-gnu", WINDOWS: "x86_64-windows-msvc"}
PROGRAMS = {LINUX: ("lmp", "lmp-conformance"), WINDOWS: ("lmp.exe",)}
LICENSES = ("LICENSE-APACHE", "LICENSE-MIT")


def cli_prefix(revision, target):
    """Omit the vendor only in download names. Manifests keep the Rust target."""
    return f"listenmesh-cli-{revision[:12]}-{PLATFORMS[target]}"


def write_tar(archive, prefix, files, programs):
    with archive.open("wb") as output:
        with gzip.GzipFile(filename="", mode="wb", fileobj=output, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as bundle:
                for name, data in files.items():
                    entry = tarfile.TarInfo(f"{prefix}/{name}")
                    entry.size = len(data)
                    entry.mode = 0o755 if name in programs else 0o644
                    bundle.addfile(entry, io.BytesIO(data))


def package(binaries, output, target, revision):
    programs = PROGRAMS[target]
    files = {name: (binaries / name).read_bytes() for name in programs}
    for name in LICENSES:
        files[name] = (ROOT / name).read_bytes()
    manifest = {
        "revision": revision,
        "target": target,
        "files": {name: sha256(data).hexdigest() for name, data in files.items()},
    }
    files["manifest.json"] = (json.dumps(manifest, indent=2) + "\n").encode("utf-8")

    if output.exists():
        raise FileExistsError(f"Output directory already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    prefix = cli_prefix(revision, target)
    extension = ".tar.gz" if target == LINUX else ".zip"
    with TemporaryDirectory(prefix=".listenmesh-cli-", dir=output.parent) as scratch:
        staged = Path(scratch) / "result"
        staged.mkdir()
        archive = staged / (prefix + extension)
        if target == LINUX:
            write_tar(archive, prefix, files, programs)
        else:
            with ZipFile(archive, "w") as bundle:
                for name, data in files.items():
                    bundle.writestr(ZipInfo(f"{prefix}/{name}"), data, compress_type=ZIP_DEFLATED)
        with archive.open("rb") as stream:
            checksum = file_digest(stream, "sha256").hexdigest()
        archive.with_name(archive.name + ".sha256").write_text(f"{checksum}  {archive.name}\n", encoding="ascii")
        staged.rename(output)
    print(f"Packaged {output / archive.name} from {revision}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("target", choices=(LINUX, WINDOWS))
    parser.add_argument("revision")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
        parser.error("The revision must be a full Git commit SHA")
    try:
        package(args.binaries, args.output, args.target, args.revision)
    except OSError as error:
        raise SystemExit(f"CLI packaging failed: {error}") from None


if __name__ == "__main__":
    main()
