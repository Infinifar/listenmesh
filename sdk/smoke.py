#!/usr/bin/env python3
"""Compile an SDK consumer and verify it on the host or an iOS simulator."""

import argparse
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from uuid import UUID


ROOT = Path(__file__).resolve().parents[1]
VECTORS = ROOT / "crates/lmp-conformance/vectors/v0.hex"
CONSUMERS = ROOT / "sdk/smoke"
IOS_SMOKE = ROOT / "sdk/ios/smoke"
IOS_SCHEME = "ListenMeshSmoke"
IOS_REPORT = "listenmesh-sdk-smoke.txt"
# A cold hosted simulator can take minutes to boot, install or launch.
# Keep a separate deadline for the app's own conformance report.
IOS_COLD_START_SECONDS = 300
IOS_REPORT_SECONDS = 90
IOS_DEPLOYMENT_TARGET = (14, 0)


def run(*command, check=True, **kwargs):
    return subprocess.run(command, cwd=ROOT, check=check, **kwargs)


def swift(sdk, work):
    bindings = sdk / "swift"
    native = sdk / "native"
    module_map = f"-fmodule-map-file={bindings / 'ListenMeshFFI.modulemap'}"
    suffix = ".dylib" if sys.platform == "darwin" else ".so"
    sdk_library = work / f"libListenMesh{suffix}"
    package = bindings / "ios"
    if package.exists():
        sources = sorted((package / "Sources/ListenMesh").rglob("*.swift"))
    else:
        sources = [bindings / "ListenMesh.swift", *sorted((ROOT / "sdk/ios/Adapters").glob("*.swift"))]
    run(
        "swiftc", "-parse-as-library", "-module-name", "ListenMesh", "-emit-library",
        "-emit-module", "-emit-module-path", work / "ListenMesh.swiftmodule", "-o", sdk_library,
        "-L", native, "-llmp_ffi", "-Xcc", module_map, *sources,
    )
    client = work / "consumer"
    run(
        "swiftc", "-parse-as-library", "-I", work, "-Xcc", module_map, "-L", work,
        "-lListenMesh", "-L", native, "-llmp_ffi", CONSUMERS / "Consumer.swift",
        CONSUMERS / "SwiftMain.swift", "-o", client,
    )
    key = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
    search = os.pathsep.join((str(work), str(native)))
    run(client, VECTORS, env={**os.environ, key: search})

    # Exercise the shipped range validator without relying on AVPlayer's probe order.
    intervals = work / "song-response"
    adapters = package / "Sources/ListenMesh" if package.exists() else ROOT / "sdk/ios/Adapters"
    validator = adapters / "SongResponse.swift"
    run("swiftc", "-parse-as-library", validator, CONSUMERS / "SongResponseTests.swift", "-o", intervals)
    run(intervals)


def prepare_ios(sdk, output):
    package = (sdk / "swift/ios").resolve()
    manifest = package / "Package.swift"
    framework = package / "ListenMeshFFI.xcframework/Info.plist"
    binary = package / "ListenMesh.xcframework/Info.plist"
    if not manifest.is_file() or not (framework.is_file() or binary.is_file()):
        raise FileNotFoundError(f"Build the iOS Swift package in {sdk} with sdk/build.py --ios")
    if output.is_relative_to(package) or output.is_relative_to(IOS_SMOKE):
        raise ValueError("Prepare the smoke project outside its template and the iOS Swift package")

    output.mkdir(parents=True)
    try:
        shutil.copytree(IOS_SMOKE, output, dirs_exist_ok=True)
        shutil.copytree(package, output / "ListenMesh", ignore=shutil.ignore_patterns(".build", ".swiftpm"))
        shutil.copy2(CONSUMERS / "Consumer.swift", output)
        shutil.copy2(VECTORS, output)
    except BaseException:
        shutil.rmtree(output)
        raise


def simctl(*arguments, timeout=IOS_COLD_START_SECONDS, **options):
    start = monotonic()
    print(f"Starting simctl {arguments[0]} (timeout {timeout}s)", flush=True)
    result = run("xcrun", "simctl", *arguments, timeout=timeout, **options)
    print(f"Finished simctl {arguments[0]} in {monotonic() - start:.1f}s", flush=True)
    return result


def simulator_targets(runtimes, sdk_version, include_oldest):
    sdk_major_minor = tuple(map(int, sdk_version.split(".")[:2]))
    candidates = []
    for runtime in runtimes:
        identifier = runtime["identifier"]
        if not runtime["isAvailable"] or not identifier.startswith("com.apple.CoreSimulator.SimRuntime.iOS-"):
            continue
        version = tuple(map(int, runtime["version"].split(".")))
        if version[:2] < IOS_DEPLOYMENT_TARGET:
            continue
        phones = [device["identifier"] for device in runtime.get("supportedDeviceTypes", [])
                  if device["identifier"].startswith("com.apple.CoreSimulator.SimDeviceType.iPhone-")
                  and "arm64" in device.get("supportedArchitectures", ["arm64"])]
        if phones:
            candidates.append((version, identifier, max(phones)))
    if not candidates:
        raise OSError(f"Install an iPhone simulator runtime compatible with iOS SDK {sdk_version}")
    preferred = max(candidates, key=lambda item: (
        item[0][:2] == sdk_major_minor, item[0][:1] == sdk_major_minor[:1], item[0]))
    targets = [preferred[1:]]
    oldest = min(candidates)
    if include_oldest and oldest[0][:2] < preferred[0][:2]:
        targets.append(oldest[1:])
    return targets


def create_simulator(name, runtime, device_type):
    result = simctl("create", name, device_type, runtime, stdout=subprocess.PIPE, text=True)
    simulator = result.stdout.strip()
    UUID(simulator)
    print(f"Testing {runtime} on a temporary {device_type.rsplit('.', 1)[-1]}", flush=True)
    return simulator


def wait_for_ios_report(report, streaming, lifecycle):
    rows = [row.split()[0] for row in VECTORS.read_text(encoding="utf-8").splitlines()
            if row.strip() and not row.startswith("#")]
    rejected = sum(".reject." in name for name in rows)
    expected = (f"Swift smoke passed {len(rows) - rejected} wire vectors, "
                f"{rejected} rejection cases, and clock/playback checks\n"
                "AVPlayer passed recovery, stale events, natural end and replay")
    if streaming:
        expected += "\nAVPlayer passed authenticated streaming, denial, retry and ranged seek"
    if lifecycle:
        expected += "\nAVPlayer passed preloading, cancellation and interruption recovery"
    deadline = monotonic() + IOS_REPORT_SECONDS
    while not report.is_file():
        if monotonic() >= deadline:
            progress = report.with_name("listenmesh-progress.txt")
            phase = progress.read_text(encoding="utf-8") if progress.exists() else "before app checks"
            raise TimeoutError(f"No iOS smoke result within {IOS_REPORT_SECONDS}s, last phase: {phase}")
        sleep(0.25)
    result = report.read_text(encoding="utf-8").strip()
    if result != expected:
        raise ValueError(f"Unexpected iOS smoke test result: {result}")
    print(result, flush=True)


def ios(sdk, work):
    if sys.platform != "darwin" or os.uname().machine != "arm64":
        raise OSError("Running the iOS smoke test requires Xcode on an Apple Silicon Mac")
    project = work / "app"
    prepare_ios(sdk, project)
    derived_data = work / "build"
    build = ("xcodebuild", "-project", project / f"{IOS_SCHEME}.xcodeproj", "-scheme", IOS_SCHEME,
             "-configuration", "Debug", "-derivedDataPath", derived_data)
    # v0.1.3 backfills have no AVPlayer music account. Decide from the
    # selected checkout so a missing class in a new binary fails the build.
    source = ROOT / os.environ.get("SDK_SOURCE", ".")
    streaming = (source / "sdk/ios/Adapters/OpenSubsonicAccount.swift").is_file()
    lifecycle = (source / "sdk/ios/Adapters/AVItemPreload.swift").is_file()
    conditions = []
    if streaming:
        conditions.append("LISTENMESH_OPENSUBSONIC")
    if lifecycle:
        conditions.append("LISTENMESH_AV_LIFECYCLE")
    if conditions:
        build += ("SWIFT_ACTIVE_COMPILATION_CONDITIONS=$(inherited) " + " ".join(conditions),)
    run(*build, "-destination", "generic/platform=iOS", "CODE_SIGNING_ALLOWED=NO", "build", timeout=360)
    sdk_version = run("xcrun", "--sdk", "iphonesimulator", "--show-sdk-version",
                      stdout=subprocess.PIPE, text=True, timeout=30).stdout.strip()
    print(f"Looking for iPhone simulator runtimes for iOS SDK {sdk_version}", flush=True)
    runtimes = json.loads(simctl("list", "runtimes", "available", "--json",
                                 stdout=subprocess.PIPE, text=True).stdout)["runtimes"]
    binary = (project / "ListenMesh/ListenMesh.xcframework").is_dir()
    for runtime, device_type in simulator_targets(runtimes, sdk_version, include_oldest=binary):
        simulator = create_simulator(work.name, runtime, device_type)
        test_ios_app(build, derived_data, simulator, binary, streaming, lifecycle)


def test_ios_app(build, derived_data, simulator, binary, streaming, lifecycle):
    try:
        run(*build, "-destination", f"platform=iOS Simulator,id={simulator}", "build", timeout=360)
        app = derived_data / "Build/Products/Debug-iphonesimulator" / f"{IOS_SCHEME}.app"
        if binary and not (app / "Frameworks/ListenMesh.framework/ListenMesh").is_file():
            raise ValueError("The app did not embed the binary ListenMesh framework")
        with (app / "Info.plist").open("rb") as info:
            bundle_id = plistlib.load(info)["CFBundleIdentifier"]
        simctl("bootstatus", simulator, "-b")
        simctl("install", simulator, app)
        simctl("launch", simulator, bundle_id)
        result = simctl("get_app_container", simulator, bundle_id, "data",
                        stdout=subprocess.PIPE, text=True, timeout=90)
        container = Path(result.stdout.strip())
        if not container.is_absolute():
            raise ValueError("Simulator did not report an absolute app data path")
        try:
            wait_for_ios_report(container / "Documents" / IOS_REPORT, streaming, lifecycle)
        except TimeoutError:
            reports = Path.home() / "Library/Logs/DiagnosticReports"
            crash = max(reports.glob(f"{IOS_SCHEME}-*.ips"), default=None)
            if crash is not None:
                # Limit diagnostics to exception type and faulting symbols.
                try:
                    info = json.loads(crash.read_text(encoding="utf-8").split("\n", 1)[1])
                    print("Simulator exception", info.get("exception", {}).get("type"), flush=True)
                    for thread in info.get("threads", []):
                        if thread.get("triggered"):
                            print([frame.get("symbol") for frame in thread["frames"][:12]], flush=True)
                except (ValueError, IndexError, OSError, KeyError):
                    print("Unable to read simulator crash metadata", flush=True)
            raise
    finally:
        try:
            simctl("shutdown", simulator, check=False, timeout=60)
        finally:
            simctl("delete", simulator, timeout=60)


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
    parser.add_argument("language", choices=("swift", "kotlin", "ios"))
    parser.add_argument("--sdk-dir", type=Path, default=ROOT / "target/listenmesh-sdk")
    parser.add_argument("--jna", type=Path, help="path to the JNA jar for Kotlin")
    parser.add_argument("--prepare-only", type=Path, help="generate the iOS smoke project in a new directory")
    args = parser.parse_args()
    if args.language == "kotlin" and not args.jna:
        parser.error("--jna is required for Kotlin")
    if args.prepare_only is not None and args.language != "ios":
        parser.error("--prepare-only is available for iOS")
    sdk = args.sdk_dir.resolve()
    try:
        if args.prepare_only is not None:
            output = args.prepare_only.resolve()
            prepare_ios(sdk, output)
            print(f"iOS smoke project prepared at {output / f'{IOS_SCHEME}.xcodeproj'}")
            return
        with TemporaryDirectory(prefix="listenmesh-sdk-smoke-") as temp:
            work = Path(temp)
            if args.language == "swift":
                swift(sdk, work)
            elif args.language == "kotlin":
                kotlin(sdk, work, args.jna.resolve())
            else:
                ios(sdk, work)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(f"SDK verification failed: {error}") from error


if __name__ == "__main__":
    main()
