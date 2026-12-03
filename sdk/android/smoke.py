#!/usr/bin/env python3
"""Build the Android SDK consumer and run it on temporary KVM emulators."""

import argparse
from contextlib import contextmanager
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from zipfile import ZipFile


ROOT = Path(__file__).resolve().parents[2]
APP = Path(__file__).with_name("app")
VECTORS = ROOT / "crates/lmp-conformance/vectors/v0.hex"
PACKAGE = "io.github.infinifar.listenmesh.verification"
ABIS = ("x86_64", "arm64-v8a")


def build_app(sdk, work, output, env):
    kotlin = sdk / "kotlin"
    bindings = kotlin / "io/github/infinifar/listenmesh/lmp_ffi.kt"
    libraries = kotlin / "jniLibs"
    if not bindings.is_file() or not all((libraries / abi / "liblmp_ffi.so").is_file() for abi in ABIS):
        raise FileNotFoundError(f"Build the Android libraries in {sdk} with sdk/build.py --android")

    project = work / "app"
    shutil.copytree(APP, project)
    sources = project / "src/main"
    shutil.copy2(ROOT / "sdk/smoke/Consumer.kt", sources / "kotlin")
    shutil.copy2(bindings, sources / "kotlin")
    (sources / "assets").mkdir()
    shutil.copy2(VECTORS, sources / "assets")
    shutil.copytree(libraries, sources / "jniLibs")
    subprocess.run(
        ["gradle", "--project-dir", project, "--no-daemon", "--console=plain", "--max-workers=8", "assembleDebug"],
        env=env, check=True, timeout=480,
    )
    apk = project / "build/outputs/apk/debug/listenmesh-android-smoke-debug.apk"
    with ZipFile(apk) as contents:
        built = {name for name in contents.namelist() if name.startswith("lib/") and name.endswith(".so")}
    expected = {f"lib/{abi}/{library}" for abi in ABIS for library in ("liblmp_ffi.so", "libjnidispatch.so")}
    if built != expected:
        raise ValueError(f"Unexpected native libraries in {apk.name}: {sorted(built)}")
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


def test_app(adb, apk, api, abi, output, env):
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
                        f"INSTRUMENTATION_RESULT: summary={summary}"}
            if not expected.issubset(report.splitlines()):
                raise ValueError(f"Android API {api}, {abi} failed instrumentation:\n{report}")
            print(f"Android API {api}, {abi}: {summary}", flush=True)
        finally:
            log.flush()
            subprocess.run([*adb, "uninstall", PACKAGE], env=env, check=False, timeout=30,
                           stdout=log, stderr=subprocess.STDOUT)


def test_emulator(android_home, adb, apk, api, abis, output, env):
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
        for abi in abis:
            test_app(target, apk, api, abi, output, env)


def smoke(sdk, android_home, output, work):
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
    apk = build_app(sdk, work, output, env)
    adb = android_home / "platform-tools/adb"
    with background([adb, "nodaemon", "server"], output / "adb.log", env) as server:
        wait_for_adb(port, server)
        test_emulator(android_home, adb, apk, 23, ABIS[:1], output, env)
        test_emulator(android_home, adb, apk, 35, ABIS, output, env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk-dir", type=Path, default=ROOT / "target/listenmesh-sdk")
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
            smoke(args.sdk_dir.resolve(), Path(android_home).resolve(), output, Path(temp))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Android SDK verification failed: {error}") from error


if __name__ == "__main__":
    main()
