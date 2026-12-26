#!/usr/bin/env python3
"""Build the Android SDK consumer and run it on temporary KVM emulators."""

import argparse
from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import shutil
import signal
import socket
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from zipfile import ZIP_STORED, ZipFile


ROOT = Path(__file__).resolve().parents[2]
APP = Path(__file__).with_name("app")
VECTORS = ROOT / "crates/lmp-conformance/vectors/v0.hex"
PACKAGE = "io.github.infinifar.listenmesh.verification"
ABIS = ("x86_64", "arm64-v8a")
BUILD_TOOLS = "36.0.0"
PAGE_SIZE = 16 * 1024
ELF64_PROGRAM_HEADER = struct.Struct("<II6Q")
PT_LOAD = 1
PT_GNU_RELRO = 0x6474E552
PF_W = 2


def verify_elf_alignment(name, data):
    if len(data) < 64 or data[:7] != b"\x7fELF\x02\x01\x01":
        raise ValueError(f"{name} must be a little-endian ELF64 library")
    # The ELF64 header gives the program header table's offset, entry size, and count.
    table = struct.unpack_from("<Q", data, 32)[0]
    size, count = struct.unpack_from("<HH", data, 54)
    end = table + size * count
    if table < 64 or end > len(data) or size != ELF64_PROGRAM_HEADER.size:
        raise ValueError(f"{name} has an invalid ELF program header table")
    segments = list(ELF64_PROGRAM_HEADER.iter_unpack(memoryview(data)[table:end]))
    loads = [segment for segment in segments if segment[0] == PT_LOAD]
    if not loads:
        raise ValueError(f"{name} has no ELF LOAD segments")
    for _, _, offset, address, _, _, _, alignment in loads:
        if alignment < PAGE_SIZE or alignment & (alignment - 1) or (address - offset) % PAGE_SIZE:
            raise ValueError(f"{name} has a LOAD segment without 16 KB alignment")
    for kind, _, _, address, _, _, memory_size, _ in segments:
        if kind != PT_GNU_RELRO:
            continue
        relro_end = address + memory_size
        if relro_end % PAGE_SIZE and any(
            flags & PF_W and start < relro_end < start + length
            for _, flags, _, start, _, _, length, _ in loads
        ):
            raise ValueError(f"{name} has writable data on the trailing GNU_RELRO page")


def verify_apk(apk, output, env):
    expected = {f"lib/{abi}/{library}" for abi in ABIS for library in ("liblmp_ffi.so", "libjnidispatch.so")}
    logfile = output / "apk-alignment.log"
    with ZipFile(apk) as contents, logfile.open("w", encoding="utf-8") as log:
        entries = [entry for entry in contents.infolist()
                   if entry.filename.startswith("lib/") and entry.filename.endswith(".so")]
        if len(entries) != len(expected) or {entry.filename for entry in entries} != expected:
            raise ValueError(f"Unexpected native libraries in {apk.name}: {sorted(e.filename for e in entries)}")
        for entry in entries:
            if entry.compress_type != ZIP_STORED:
                raise ValueError(f"{entry.filename} must be stored uncompressed in {apk.name}")
            verify_elf_alignment(entry.filename, contents.read(entry))
            print(f"{entry.filename}: ELF alignment verified", file=log)
        log.flush()
        zipalign = Path(env["ANDROID_HOME"]) / "build-tools" / BUILD_TOOLS / "zipalign"
        result = subprocess.run([zipalign, "-c", "-P", "16", "-v", "4", apk], env=env, timeout=30,
                                stdout=log, stderr=subprocess.STDOUT)
    if result.returncode:
        raise ValueError(f"{apk.name} failed 16 KB ZIP alignment. See {logfile}")


def add_sdk_sources(sdk, sources):
    kotlin = sdk / "kotlin"
    bindings = kotlin / "io/github/infinifar/listenmesh/lmp_ffi.kt"
    libraries = kotlin / "jniLibs"
    if not bindings.is_file() or not all((libraries / abi / "liblmp_ffi.so").is_file() for abi in ABIS):
        raise FileNotFoundError(f"Build the Android libraries in {sdk} with sdk/build.py --android")

    shutil.copy2(bindings, sources / "kotlin")
    # Compile the shipped adapter sources, including any SDK packaging mistakes.
    for name in ("RoomConnection", "Media3RoomPlayer", "OpenSubsonicMedia3", "RoomPlayer", "OpenSubsonicAccount", "StreamingSource"):
        shutil.copy2(kotlin / f"android/{name}.kt", sources / "kotlin")
    shutil.copytree(libraries, sources / "jniLibs")


def build_app(sdk, work, output, env, aar=None):
    project = work / "app"
    sources = project / "src/main"
    if aar:
        # Keep the AAR consumer independent of the bindings, JNI files and SDK sources.
        shutil.copytree(APP, project, ignore=shutil.ignore_patterns("kotlin"))
        (sources / "kotlin").mkdir()
        for name in ("Media3Smoke.kt", "RoomPairSmoke.kt", "FixtureServer.kt"):
            shutil.copy2(APP / "src/main/kotlin" / name, sources / "kotlin")
        shutil.copy2(APP.parent / "binary/SdkInstrumentation.kt", sources / "kotlin")
        shutil.copy2(aar, project / "listenmesh.aar")
        variant = "release"
    else:
        shutil.copytree(APP, project)
        add_sdk_sources(sdk, sources)
        variant = "debug"
    shutil.copy2(ROOT / "sdk/smoke/Consumer.kt", sources / "kotlin")
    (sources / "assets").mkdir()
    shutil.copy2(VECTORS, sources / "assets")
    if (work / "room.pem").exists():
        shutil.copy2(work / "room.pem", sources / "assets")
    subprocess.run(
        ["gradle", "--project-dir", project, "--no-daemon", "--console=plain", "--max-workers=8",
         f"assemble{variant.capitalize()}"],
        env=env, check=True, timeout=480,
    )
    apk = project / f"build/outputs/apk/{variant}/listenmesh-android-smoke-{variant}.apk"
    verify_apk(apk, output, env)
    return Path(shutil.copy2(apk, output / apk.name))


@contextmanager
def background(command, logfile, env):
    with logfile.open("wb") as log:
        process = subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=10)


def console_port():
    for port in range(5554, 5682, 2):
        with socket.socket() as console, socket.socket() as adb:
            try:
                console.bind(("127.0.0.1", port))
                adb.bind(("127.0.0.1", port + 1))
            except OSError:
                continue
            return port
    raise OSError("No free Android emulator port pair")


def wait_for_adb(port, server):
    deadline = monotonic() + 10
    while server.poll() is None and monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                return
        except OSError:
            sleep(0.25)
    raise OSError("The Android smoke test's ADB server did not start")


def wait_for_boot(adb, process, env, api, logfile):
    deadline = monotonic() + 150
    while process.poll() is None and monotonic() < deadline:
        try:
            boot = subprocess.run(
                [*adb, "shell", "getprop", "sys.boot_completed"],
                env=env, capture_output=True, text=True, timeout=5,
            )
        except subprocess.TimeoutExpired:
            continue
        if boot.returncode == 0 and boot.stdout.strip() == "1":
            return
        sleep(2)
    raise OSError(f"Android API {api} failed to boot. See {logfile}")


def expected_summary():
    cases = [line.split()[0] for line in VECTORS.read_text(encoding="utf-8").splitlines()
             if line.strip() and not line.startswith("#")]
    rejected = sum(".reject." in name for name in cases)
    return (f"Kotlin smoke passed {len(cases) - rejected} wire vectors, "
            f"{rejected} rejection cases, and clock/playback checks")


def test_app(adb, apk, api, abi, output, env, binary=False):
    with (output / f"api{api}-{abi}.log").open("w", encoding="utf-8") as log:
        subprocess.run([*adb, "install", "--abi", abi, apk], env=env, check=True, timeout=90,
                       stdout=log, stderr=subprocess.STDOUT)
        try:
            package = subprocess.check_output([*adb, "shell", "dumpsys", "package", PACKAGE],
                                              env=env, text=True, timeout=30)
            installed = {line.strip() for line in package.splitlines() if "primaryCpuAbi=" in line}
            log.write("\n".join(sorted(installed)) + "\n")
            if f"primaryCpuAbi={abi}" not in installed:
                raise ValueError(f"Android API {api} did not install the {abi} SDK: {installed}")

            report = subprocess.check_output(
                [*adb, "shell", "am", "instrument", "-w", f"{PACKAGE}/.SdkInstrumentation"],
                env=env, text=True, timeout=90,
            )
            log.write(report)
            summary = expected_summary()
            expected = {"INSTRUMENTATION_CODE: -1", f"INSTRUMENTATION_RESULT: sdk={api}",
                        "INSTRUMENTATION_RESULT: media3=ExoPlayer playback, seek and completion passed",
                        f"INSTRUMENTATION_RESULT: summary={summary}"}
            if binary:
                expected.add("INSTRUMENTATION_RESULT: binary=RoomConnection and RoomPlayer initialized and closed")
            else:
                expected.add("INSTRUMENTATION_RESULT: player=streaming, scheduled playback, seek and preload passed")
            if not expected.issubset(report.splitlines()):
                raise ValueError(f"Android API {api}, {abi} failed instrumentation:\n{report}")
            print(f"Android API {api}, {abi}: {summary}", flush=True)
        finally:
            log.flush()
            subprocess.run([*adb, "uninstall", PACKAGE], env=env, check=False, timeout=30,
                           stdout=log, stderr=subprocess.STDOUT)


@contextmanager
def emulator_device(android_home, adb, api, output, env):
    avdmanager = android_home / "cmdline-tools/16.0/bin/avdmanager"
    image = f"system-images;android-{api};google_apis;x86_64"
    name = f"listenmesh-api{api}"
    subprocess.run([avdmanager, "create", "avd", "--name", name, "--package", image],
                   env=env, input="no\n", text=True, check=True, timeout=90)
    port = console_port()
    command = [android_home / "emulator/emulator", "-avd", name, "-port", str(port), "-accel", "on",
               "-no-window", "-no-audio", "-no-boot-anim", "-no-snapshot", "-gpu", "swiftshader_indirect",
               "-no-metrics"]
    logfile = output / f"emulator-api{api}.log"
    target = (adb, "-s", f"emulator-{port}")
    print(f"Booting Android API {api} on emulator-{port}", flush=True)
    with background(command, logfile, env) as emulator:
        wait_for_boot(target, emulator, env, api, logfile)
        yield target


def android_environment(android_home, work):
    with socket.socket() as port_probe:
        port_probe.bind(("127.0.0.1", 0))
        port = port_probe.getsockname()[1]
    user_home = work / "android-user"
    avd_home = work / "avd"
    user_home.mkdir()
    avd_home.mkdir()
    env = {**os.environ, "ANDROID_HOME": str(android_home), "ANDROID_USER_HOME": str(user_home),
           "ANDROID_EMULATOR_HOME": str(user_home), "ANDROID_AVD_HOME": str(avd_home),
           "ANDROID_ADB_SERVER_PORT": str(port), "ADB_SERVER_SOCKET": f"tcp:localhost:{port}"}
    return env, port


def smoke(sdk, android_home, output, work, room_server=None, aar=None):
    env, port = android_environment(android_home, work)
    if room_server:
        import room_pair
        room_pair.certificate(work)
    apk = build_app(sdk, work, output, env, aar)
    adb = android_home / "platform-tools/adb"
    with background([adb, "nodaemon", "server"], output / "adb.log", env) as server:
        wait_for_adb(port, server)
        with ExitStack() as devices:
            older = devices.enter_context(emulator_device(android_home, adb, 23, output, env))
            test_app(older, apk, 23, ABIS[0], output, env, binary=bool(aar))
            if not room_server:
                devices.close()
            newer = devices.enter_context(emulator_device(android_home, adb, 35, output, env))
            for abi in ABIS:
                test_app(newer, apk, 35, abi, output, env, binary=bool(aar))
            if room_server:
                room_pair.exercise(room_server, (older, newer), apk, PACKAGE, work, output, env, background)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--sdk-dir", type=Path, default=ROOT / "target/listenmesh-sdk")
    mode.add_argument("--aar", type=Path, help="Run an independent minified consumer of the release AAR")
    parser.add_argument("--room-server", type=Path, help="Path to lmp for the two-device WSS check")
    parser.add_argument("--output", type=Path, default=ROOT / "target/listenmesh-android")
    args = parser.parse_args()
    android_home = os.environ.get("ANDROID_HOME")
    if not android_home:
        parser.error("Set ANDROID_HOME to the SDK with the API 23 and 35 Google APIs x86_64 images")

    def terminate(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, terminate)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    try:
        with TemporaryDirectory(prefix="listenmesh-android-") as temp:
            smoke(args.sdk_dir.resolve(), Path(android_home).resolve(), output, Path(temp), args.room_server, args.aar)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Android SDK verification failed: {error}") from error


if __name__ == "__main__":
    main()
