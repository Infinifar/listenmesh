#!/usr/bin/env python3
"""Build the native ListenMesh library and generate its Swift and Kotlin bindings."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[1]
LICENSE_FILES = ("LICENSE-APACHE", "LICENSE-MIT")
SDK_ENTRIES = {"native", "swift", "kotlin", *LICENSE_FILES}


def cargo(*arguments, **options):
    return subprocess.run(["cargo", *arguments], cwd=ROOT, check=True, **options)


def host_library():
    build = cargo(
        "build", "--release", "--locked", "-p", "lmp-ffi", "--lib",
        "--message-format=json-render-diagnostics", stdout=subprocess.PIPE, text=True,
    )
    libraries = []
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "lmp_ffi":
            libraries.extend(
                Path(name) for name in message["filenames"]
                if Path(name).suffix in {".so", ".dylib", ".dll"}
            )
    if len(libraries) != 1:
        raise SystemExit("Cargo must produce one host dynamic library for lmp-ffi")
    return libraries[0]


def generate(library, language, output):
    cargo(
        "run", "--locked", "-p", "lmp-ffi", "--features", "bindgen", "--bin", "lmp-bindgen", "--",
        "generate", "--language", language, "--no-format", "--out-dir", output, library,
    )


def build_sdk(output, android):
    library = host_library()
    native = output / "native"
    native.mkdir(parents=True)
    shutil.copy2(library, native)
    for language in ("swift", "kotlin"):
        generate(library, language, output / language)
    if android:
        cargo(
            "ndk", "-t", "arm64-v8a", "-t", "x86_64", "-p", "23",
            "-o", output / "kotlin/jniLibs", "build", "--release", "--locked", "-p", "lmp-ffi", "--lib",
        )
    for license_file in LICENSE_FILES:
        shutil.copy2(ROOT / license_file, output)


def install_sdk(staged, output):
    previous = staged.with_name("previous")
    try:
        if output.exists():
            if any(entry.name not in SDK_ENTRIES for entry in output.iterdir()):
                raise OSError(f"Use a dedicated SDK output directory: {output}")
            output.rename(previous)
        staged.rename(output)
    except BaseException:
        if previous.exists() and not output.exists():
            previous.rename(output)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out-dir", type=Path, default=ROOT / "target/listenmesh-sdk",
        help="dedicated SDK directory replaced after a successful build",
    )
    parser.add_argument(
        "--android", action="store_true", help="also build jniLibs for arm64-v8a and x86_64",
    )
    args = parser.parse_args()
    output = args.out_dir.resolve()
    try:
        output.parent.mkdir(parents=True, exist_ok=True)
        with TemporaryDirectory(prefix=".listenmesh-sdk-", dir=output.parent) as temp:
            staged = Path(temp) / "sdk"
            build_sdk(staged, args.android)
            install_sdk(staged, output)
    except (OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"SDK build failed: {error}") from error
    print(f"ListenMesh SDK generated at {output}")


if __name__ == "__main__":
    main()
