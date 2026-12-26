#!/usr/bin/env python3
"""Build the native ListenMesh library and generate its Swift and Kotlin bindings."""

import argparse
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[1]
LICENSE_FILES = ("LICENSE-APACHE", "LICENSE-MIT")
SDK_ENTRIES = {"native", "swift", "kotlin", *LICENSE_FILES}
IOS_SLICES = (
    ("aarch64-apple-ios", "ios-arm64", None),
    ("aarch64-apple-ios-sim", "ios-arm64-simulator", "simulator"),
)


def cargo(*arguments, **options):
    return subprocess.run(["cargo", *arguments], cwd=ROOT, check=True, **options)


def build_library(suffixes, *arguments, env=None):
    build = cargo(
        *arguments,
        "--message-format=json-render-diagnostics", stdout=subprocess.PIPE, text=True, env=env,
    )
    libraries = []
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "lmp_ffi":
            libraries.extend(
                Path(name) for name in message["filenames"]
                if Path(name).suffix in suffixes
            )
    if len(libraries) != 1:
        raise SystemExit(f"Cargo must produce one lmp-ffi library with suffix in {suffixes}")
    return libraries[0]


def host_library():
    return build_library(
        (".so", ".dylib", ".dll"), "build", "--release", "--locked", "-p", "lmp-ffi", "--lib",
    )


def generate(library, language, output):
    cargo(
        "run", "--locked", "-p", "lmp-ffi", "--features", "bindgen", "--bin", "lmp-bindgen", "--",
        "generate", "--language", language, "--no-format", "--out-dir", output, library,
    )


def build_ios(swift, target_dir):
    package = swift / "ios"
    sources = package / "Sources" / "ListenMesh"
    sources.mkdir(parents=True)
    shutil.copy2(swift / "ListenMesh.swift", sources)
    for adapter in sorted((ROOT / "sdk/ios/Adapters").glob("*.swift")):
        shutil.copy2(adapter, sources)
    shutil.copy2(ROOT / "sdk/ios/Package.swift", package)
    for license_file in LICENSE_FILES:
        shutil.copy2(ROOT / license_file, package)

    framework = package / "ListenMeshFFI.xcframework"
    slices = []
    # Keep the archive deployment target aligned with sdk/ios/Package.swift.
    build_env = {**os.environ, "IPHONEOS_DEPLOYMENT_TARGET": "14.0"}
    for target, identifier, variant in IOS_SLICES:
        archive = build_library(
            (".a",), "rustc", "--release", "--locked", "-p", "lmp-ffi", "--lib",
            "--target", target, "--crate-type", "staticlib", "--target-dir", target_dir, env=build_env,
        )
        directory = framework / identifier
        headers = directory / "Headers"
        headers.mkdir(parents=True)
        shutil.copy2(archive, directory)
        shutil.copy2(swift / "ListenMeshFFI.h", headers)
        shutil.copy2(swift / "ListenMeshFFI.modulemap", headers / "module.modulemap")
        library = {
            "LibraryIdentifier": identifier,
            "LibraryPath": archive.name,
            "HeadersPath": headers.name,
            "SupportedArchitectures": ["arm64"],
            "SupportedPlatform": "ios",
        }
        if variant:
            library["SupportedPlatformVariant"] = variant
        slices.append(library)

    with (framework / "Info.plist").open("wb") as info:
        plistlib.dump({
            "AvailableLibraries": slices,
            "CFBundlePackageType": "XFWK",
            "XCFrameworkFormatVersion": "1.0",
        }, info)


def build_sdk(output, android, ios=False):
    library = host_library()
    native = output / "native"
    native.mkdir(parents=True)
    shutil.copy2(library, native)
    for language in ("swift", "kotlin"):
        generate(library, language, output / language)
    if ios:
        # Cargo can reuse archives built with a different deployment target.
        with TemporaryDirectory(prefix="listenmesh-ios-", dir=output.parent) as target_dir:
            build_ios(output / "swift", target_dir)
    if android:
        adapters = output / "kotlin/android"
        adapters.mkdir()
        for name in ("RoomConnection", "Media3RoomPlayer", "OpenSubsonicMedia3", "RoomPlayer", "OpenSubsonicAccount", "StreamingSource"):
            shutil.copy2(ROOT / f"sdk/android/app/src/main/kotlin/{name}.kt", adapters)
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
    parser.add_argument(
        "--ios", action="store_true", help="also build the ARM64 iOS device and simulator Swift package",
    )
    args = parser.parse_args()
    output = args.out_dir.resolve()
    try:
        output.parent.mkdir(parents=True, exist_ok=True)
        with TemporaryDirectory(prefix=".listenmesh-sdk-", dir=output.parent) as temp:
            staged = Path(temp) / "sdk"
            build_sdk(staged, args.android, args.ios)
            install_sdk(staged, output)
    except (OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"SDK build failed: {error}") from error
    print(f"ListenMesh SDK generated at {output}")


if __name__ == "__main__":
    main()
