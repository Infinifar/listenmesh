#!/usr/bin/env python3
"""Compile a separate Swift or Kotlin consumer and verify the native SDK."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[1]
VECTORS = ROOT / "crates/lmp-conformance/vectors/v0.hex"
CONSUMERS = ROOT / "sdk/smoke"


def run(*command, **kwargs):
    subprocess.run(command, cwd=ROOT, check=True, **kwargs)


def swift(sdk, work):
    bindings = sdk / "swift"
    native = sdk / "native"
    module_map = f"-fmodule-map-file={bindings / 'ListenMeshFFI.modulemap'}"
    suffix = ".dylib" if sys.platform == "darwin" else ".so"
    sdk_library = work / f"libListenMesh{suffix}"
    run(
        "swiftc", "-parse-as-library", "-module-name", "ListenMesh", "-emit-library",
        "-emit-module", "-emit-module-path", work / "ListenMesh.swiftmodule", "-o", sdk_library,
        "-L", native, "-llmp_ffi", "-Xcc", module_map, bindings / "ListenMesh.swift",
    )
    client = work / "consumer"
    run(
        "swiftc", "-parse-as-library", "-I", work, "-Xcc", module_map, "-L", work,
        "-lListenMesh", "-L", native, "-llmp_ffi", CONSUMERS / "Consumer.swift", "-o", client,
    )
    key = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
    search = os.pathsep.join((str(work), str(native)))
    run(client, VECTORS, env={**os.environ, key: search})


def kotlin(sdk, work, jna):
    bindings = sdk / "kotlin/io/github/infinifar/listenmesh/lmp_ffi.kt"
    native = sdk / "native"
    sdk_jar = work / "listenmesh.jar"
    client_jar = work / "consumer.jar"
    run("kotlinc", bindings, "-classpath", jna, "-d", sdk_jar)
    libraries = os.pathsep.join((str(jna), str(sdk_jar)))
    run("kotlinc", CONSUMERS / "Consumer.kt", "-classpath", libraries, "-include-runtime", "-d", client_jar)
    classpath = os.pathsep.join((str(client_jar), libraries))
    java_home = os.environ.get("JAVA_HOME")
    java = Path(java_home) / "bin" / ("java.exe" if os.name == "nt" else "java") if java_home else "java"
    run(java, f"-Djna.library.path={native}", "-Djna.nosys=true", "-cp", classpath, "ConsumerKt", VECTORS)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language", choices=("swift", "kotlin"))
    parser.add_argument("--sdk-dir", type=Path, default=ROOT / "target/listenmesh-sdk")
    parser.add_argument("--jna", type=Path, help="path to the JNA jar for Kotlin")
    args = parser.parse_args()
    if args.language == "kotlin" and not args.jna:
        parser.error("--jna is required for Kotlin")
    sdk = args.sdk_dir.resolve()
    try:
        with TemporaryDirectory(prefix="listenmesh-sdk-smoke-") as temp:
            work = Path(temp)
            if args.language == "swift":
                swift(sdk, work)
            else:
                kotlin(sdk, work, args.jna.resolve())
    except (OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"SDK verification failed: {error}") from error


if __name__ == "__main__":
    main()
