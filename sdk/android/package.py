#!/usr/bin/env python3
"""Build a release AAR using only the files exported by sdk/build.py --android."""

import argparse
from io import BytesIO
from pathlib import Path
import shutil
import struct
import subprocess
from tempfile import TemporaryDirectory
from zipfile import BadZipFile, ZipFile

from smoke import ABIS, ROOT, verify_elf_alignment


LIBRARY = Path(__file__).with_name("library")
ADAPTERS = ("RoomConnection", "Media3RoomPlayer", "RoomPlayer", "OpenSubsonicAccount", "StreamingSource",
            "OpenSubsonicMedia3")
LICENSES = ("LICENSE-APACHE", "LICENSE-MIT")


def verify_aar(aar):
    with ZipFile(aar) as archive:
        entries = archive.namelist()
        if len(entries) != len(set(entries)):
            raise ValueError("Duplicate entries in Android SDK")
        for required in ("AndroidManifest.xml", "proguard.txt"):
            if not archive.read(required):
                raise ValueError(f"Empty {required} in Android SDK")
        if any(name.startswith("assets/") or name.endswith(".kt") for name in entries):
            raise ValueError("Unexpected assets or source files in Android SDK")
        libs = {name for name in entries if name.endswith(".so")}
        if libs != {f"jni/{abi}/liblmp_ffi.so" for abi in ABIS}:
            raise ValueError(f"Unexpected Android SDK native libraries: {sorted(libs)}")
        for abi, machine in (("arm64-v8a", 183), ("x86_64", 62)):
            name = f"jni/{abi}/liblmp_ffi.so"
            data = archive.read(name)
            verify_elf_alignment(name, data)
            if struct.unpack_from("<H", data, 18)[0] != machine:
                raise ValueError(f"Wrong ELF architecture in {name}")
        with ZipFile(BytesIO(archive.read("classes.jar"))) as jar:
            modules = [name for name in jar.namelist() if name.endswith(".kotlin_module")]
            if modules != ["META-INF/listenmesh-android.kotlin_module"] or not jar.read(modules[0]):
                raise ValueError(f"Unexpected Android SDK Kotlin module: {modules}")
            package = "io/github/infinifar/listenmesh/"
            for name in ("RoomClient", "PlayerAdapter", *("example/" + adapter for adapter in ADAPTERS)):
                jar.getinfo(f"{package}{name}.class")
            for license_file in LICENSES:
                if jar.read(f"META-INF/listenmesh/{license_file}") != (ROOT / license_file).read_bytes():
                    raise ValueError(f"Unexpected {license_file} in Android SDK")
            for name in jar.namelist():
                if name.endswith(".class") and (not name.startswith(package) or
                                                name.startswith(package + "verification/")):
                    raise ValueError(f"Unexpected consumer or dependency class in Android SDK: {name}")


def package(sdk, output):
    output.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".listenmesh-aar-", dir=output) as temp:
        project = Path(temp) / "library"
        shutil.copytree(LIBRARY, project)
        main = project / "src/main"
        sources = main / "kotlin"
        sources.mkdir()
        shutil.copy2(sdk / "kotlin/io/github/infinifar/listenmesh/lmp_ffi.kt", sources)
        for adapter in ADAPTERS:
            shutil.copy2(sdk / f"kotlin/android/{adapter}.kt", sources)
        for abi in ABIS:
            destination = main / "jniLibs" / abi
            destination.mkdir(parents=True)
            shutil.copy2(sdk / "kotlin/jniLibs" / abi / "liblmp_ffi.so", destination)
        licenses = main / "resources/META-INF/listenmesh"
        licenses.mkdir(parents=True)
        for license_file in LICENSES:
            shutil.copy2(sdk / license_file, licenses)
        subprocess.run(
            ["gradle", "--project-dir", project, "--no-daemon", "--console=plain", "--max-workers=8",
             "assembleRelease"], check=True, timeout=480,
        )
        aar, = (project / "build/outputs/aar").glob("*-release.aar")
        verify_aar(aar)
        aar.replace(output / "listenmesh.aar")
    print(f"Verified Android SDK at {output / 'listenmesh.aar'}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk-dir", type=Path, default=ROOT / "target/listenmesh-sdk")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "target/listenmesh-android-dist")
    args = parser.parse_args()
    try:
        package(args.sdk_dir.resolve(), args.out_dir.resolve())
    except (OSError, KeyError, ValueError, BadZipFile, subprocess.SubprocessError) as error:
        raise SystemExit(f"Android SDK packaging failed: {error}") from error


if __name__ == "__main__":
    main()
