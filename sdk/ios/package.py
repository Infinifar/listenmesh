#!/usr/bin/env python3
"""Link Swift and Rust into one binary Swift package for ARM64 iOS apps."""

import argparse
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
from tempfile import TemporaryDirectory
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TEMPLATE = HERE / "binary"
SLICES = (("iphoneos", "ios-arm64"), ("iphonesimulator", "ios-arm64-simulator"))


def prepare_project(package, project, identifier):
    project.mkdir()
    shutil.copytree(TEMPLATE / "ListenMesh.xcodeproj", project / "ListenMesh.xcodeproj")
    # The target's Xcode synchronized group compiles the same sources as SwiftPM.
    shutil.copytree(package / "Sources/ListenMesh", project / "Sources")
    native = package / "ListenMeshFFI.xcframework" / identifier
    # UniFFI exposes C types in its public Swift signatures. An umbrella
    # header lets the module interface resolve them without a second SDK.
    shutil.copy2(native / "Headers/ListenMeshFFI.h", project / "ListenMesh.h")
    shutil.copy2(native / "liblmp_ffi.a", project)


def build_framework(package, work, platform, identifier, version):
    project = work / identifier
    prepare_project(package, project, identifier)
    products = project / "Products"
    subprocess.run([
        "xcodebuild", "-project", "ListenMesh.xcodeproj", "-target", "ListenMesh",
        "-sdk", platform, "-configuration", "Release", f"CONFIGURATION_BUILD_DIR={products}",
        f"MARKETING_VERSION={version}", "build",
    ], cwd=project, check=True)
    framework = products / "ListenMesh.framework"
    binary = framework / "ListenMesh"
    subprocess.run(["xcrun", "lipo", binary, "-verify_arch", "arm64"], check=True)
    # Force the app test to load the stable interface, even on this Xcode.
    modules = framework / "Modules/ListenMesh.swiftmodule"
    for compiled in modules.glob("*.swiftmodule"):
        compiled.unlink()
    stem = "arm64-apple-ios" + ("-simulator" if platform == "iphonesimulator" else "")
    interface = (modules / f"{stem}.swiftinterface").read_text(encoding="utf-8")
    if "import ListenMeshFFI" in interface or not all(
        f"class {name}" in interface for name in ("RoomClient", "WebSocketRoom", "AVRoomPlayer")
    ):
        raise ValueError(f"Incomplete {platform} interface")
    return framework


def package_ios(source, output):
    package = source / "target/listenmesh-sdk/swift/ios"
    with (source / "crates/lmp-core/Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    output.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-ios-", dir=output.parent) as scratch:
        work = Path(scratch)
        dist = work / "ListenMesh"
        dist.mkdir()
        shutil.copy2(TEMPLATE / "Package.swift", dist)
        for license_file in ("LICENSE-APACHE", "LICENSE-MIT"):
            shutil.copy2(package / license_file, dist)
        framework = dist / "ListenMesh.xcframework"
        command = ["xcodebuild", "-create-xcframework"]
        for platform, identifier in SLICES:
            command += ["-framework", build_framework(package, work, platform, identifier, version)]
        subprocess.run([*command, "-output", framework], check=True)
        with (framework / "Info.plist").open("rb") as info:
            libraries = plistlib.load(info)["AvailableLibraries"]
        if sorted(lib["LibraryIdentifier"] for lib in libraries) != sorted(i for _, i in SLICES):
            raise ValueError("Expected iOS device and simulator frameworks")
        archive = work / "listenmesh-ios.zip"
        with ZipFile(archive, "x", compression=ZIP_DEFLATED) as bundle:
            for path in sorted(dist.rglob("*")):
                if path.is_file():
                    bundle.write(path, path.relative_to(dist))
        os.replace(archive, output / archive.name)
        print(f"Packaged iOS SDK {version} in {output / archive.name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-root", type=Path, default=ROOT, help="checkout built by sdk/build.py --ios")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "target/listenmesh-ios-dist")
    args = parser.parse_args()
    try:
        package_ios(args.source_root.resolve(), args.out_dir.resolve())
    except (OSError, KeyError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(f"iOS SDK packaging failed: {error}") from error


if __name__ == "__main__":
    main()
