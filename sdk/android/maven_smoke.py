#!/usr/bin/env python3
"""Build and replace a standalone Maven consumer without clearing application data."""

import argparse
from hashlib import sha256
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import wave
from zipfile import BadZipFile, ZipFile

import room_pair
import smoke

sys.path.insert(0, str(smoke.ROOT / "tools"))
try:
    import prepare_mobile_distribution as distribution
finally:
    sys.path.pop(0)

APP = Path(__file__).with_name("maven-consumer")
PACKAGE = "org.example.roomconsumer"
BASELINE = "0.1.3"
BASELINE_SHA256 = "82a954aca1f7ab348436db449eb5b7306353c757a87c8d8b5f1b69d472de4541"
# The original AAR had no POM. These are the dependencies from its
# packaging commit 36d1766, with the library's API and runtime scopes.
BASELINE_DEPENDENCIES = {
    ("androidx.media3", "media3-exoplayer"): ("1.11.2", "compile", False),
    ("com.squareup.okhttp3", "okhttp"): ("4.12.0", "compile", False),
    ("net.java.dev.jna", "jna"): ("5.18.1", "runtime", True),
}
API = 35


def add_version(work, version, aar, *, expected=None, dependencies=None):
    # Consume the portable repository exactly as a downstream app would.
    dest = work / f"preview-{version}"
    distribution.write_maven(aar, dest, version, expected=expected, dependencies=dependencies)
    group = distribution.GROUP.replace(".", "/")
    artifact = distribution.ARTIFACT
    stem = f"{group}/{artifact}/{version}/{artifact}-{version}"
    with ZipFile(dest / "release" / f"listenmesh-sdk-android-{version}-maven.zip") as bundle:
        for suffix in (".pom", ".aar"):
            name = stem + suffix
            data = bundle.read(name)
            checksum = sha256(data).hexdigest()
            if bundle.read(name + ".sha256") != f"{checksum}\n".encode("ascii"):
                raise ValueError(f"Invalid checksum for {name}")
            if suffix == ".aar" and data != aar.read_bytes():
                raise ValueError("Distribution changed the source AAR")
            path = work / "maven" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("xb") as stream:
                stream.write(data)


def build(version, work, output, env, offline):
    project = work / "app"
    logdir = output / version
    logdir.mkdir(parents=True, exist_ok=True)
    command = ["gradle", "--project-dir", project, "--no-daemon", "--console=plain", "--max-workers=6",
               f"-PsdkRepository={(work / 'maven').as_uri()}", f"-PsdkVersion={version}", "assembleRelease"]
    if offline:
        command.insert(1, "--offline")
    subprocess.run(command, env=env, check=True, timeout=480)
    apk = project / "build/outputs/apk/release/room-consumer-release.apk"
    smoke.verify_apk(apk, logdir, env)
    return Path(shutil.copy2(apk, logdir / apk.name))


def packages(args, work, output, env):
    if sha256(args.baseline.read_bytes()).hexdigest() != BASELINE_SHA256:
        raise ValueError("Use the original v0.1.3 GitHub Release AAR")
    if args.candidate.read_bytes() == args.baseline.read_bytes():
        raise ValueError("Upgrade requires a distinct candidate AAR")
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", args.version) or (
            tuple(map(int, args.version.split("."))) <= tuple(map(int, BASELINE.split(".")))):
        raise ValueError(f"Expected a preview version newer than {BASELINE}")
    add_version(work, BASELINE, args.baseline, expected=BASELINE_SHA256, dependencies=BASELINE_DEPENDENCIES)
    add_version(work, args.version, args.candidate)
    room_pair.certificate(work)
    project = work / "app"
    shutil.copytree(APP, project, ignore=shutil.ignore_patterns("build", ".gradle", "local.properties"))
    assets = project / "src/main/assets"
    assets.mkdir()
    shutil.copy2(work / "room.pem", assets)
    with wave.open(str(assets / "song-42.wav"), "wb") as audio:
        audio.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
        audio.writeframes(bytes(2 * 8000 * 60))
    return {version: build(version, work, output, env, args.offline) for version in (BASELINE, args.version)}


def validate(report, version, step, previous):
    match = re.search(rf"^INSTRUMENTATION_RESULT: room={re.escape(version)} {step} (\d+) (\d+) (\d+) (\d+)$",
                      report, re.MULTILINE)
    if not match or "INSTRUMENTATION_CODE: -1" not in report.splitlines():
        raise ValueError(f"Android SDK {version}, step {step} failed:\n{report}")
    start, cut, resumed, paused = map(int, match.groups())
    if not (start == previous and cut >= start + 800 and resumed >= cut + 500 and paused >= resumed - 250):
        raise ValueError(f"Unexpected playback progress at step {step}: {match.groups()}")
    print(f"Android {version} step {step}: start={start}, disconnect={cut}, resumed={resumed}, paused={paused} ms",
          flush=True)
    return paused


def replace(adb, packages, version, port, output, env):
    def device(*args, timeout=90):
        return subprocess.check_output([*adb, *args], env=env, timeout=timeout, text=True,
                                       stderr=subprocess.STDOUT)

    try:
        device("reverse", "tcp:19443", f"tcp:{port}")
        previous = 0
        for step, sdk in enumerate((BASELINE, version, BASELINE)):
            install = device("install", "-r", "--abi", "x86_64", packages[sdk])
            report = device("shell", "am", "instrument", "-w", "-e", "step", str(step),
                            f"{PACKAGE}/.RoomInstrumentation")
            (output / f"install-{step}-{sdk}.log").write_text(install + report, encoding="utf-8")
            previous = validate(report, sdk, step, previous)
    finally:
        for cleanup in [("reverse", "--remove", "tcp:19443"), ("uninstall", PACKAGE)]:
            try:
                device(*cleanup, timeout=30)
            except (OSError, subprocess.SubprocessError) as error:
                print(f"ADB cleanup failed: {error}", file=sys.stderr)


def run(args, work, home, output):
    env, port = smoke.android_environment(home, work)
    apks = packages(args, work, output, env)
    if args.build_only:
        print("Built and verified both minified Maven APKs. Emulator checks skipped.")
        return
    adb = home / "platform-tools/adb"
    with smoke.background([adb, "nodaemon", "server"], output / "adb.log", env) as server:
        smoke.wait_for_adb(port, server)
        with smoke.emulator_device(home, adb, API, output, env) as target:
            servers = [(args.room_server, output, "room-state")]
            if args.baseline_room_server is not None:
                baseline_logs = output / "baseline-room-server"
                baseline_logs.mkdir(exist_ok=True)
                servers.append((args.baseline_room_server, baseline_logs, "baseline-room-state"))
            for binary, logs, state in servers:
                print(f"Testing Maven replacement against {binary}", flush=True)
                with room_pair.room_service(binary, work, logs, env, smoke.background,
                                            room="demo", state=state) as remote:
                    replace(target, apks, args.version, remote, logs, env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True, help="Original v0.1.3 release AAR")
    parser.add_argument("--candidate", type=Path, required=True, help="New SDK release AAR")
    parser.add_argument("--version", default="0.1.4", help="Local Maven preview version of the candidate")
    parser.add_argument("--offline", action="store_true", help="Use Gradle's existing offline cache")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--room-server", type=Path, help="Path to lmp for a full emulator check")
    mode.add_argument("--build-only", action="store_true", help="Verify APK contents without starting ADB")
    parser.add_argument("--baseline-room-server", type=Path,
                        help="Repeat the same upgrade and rollback against a released lmp in a separate room")
    parser.add_argument("--output", type=Path, default=smoke.ROOT / "target/listenmesh-maven-smoke")
    args = parser.parse_args()
    if args.baseline_room_server and args.build_only:
        parser.error("--baseline-room-server requires --room-server")
    if not os.environ.get("ANDROID_HOME"):
        parser.error("Set ANDROID_HOME to the Android SDK")

    def terminate(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, terminate)
    try:
        with TemporaryDirectory(prefix="listenmesh-maven-") as temp:
            run(args, Path(temp), Path(os.environ["ANDROID_HOME"]).resolve(), args.output.resolve())
    except (OSError, ValueError, KeyError, BadZipFile, subprocess.SubprocessError) as error:
        if isinstance(error, subprocess.CalledProcessError) and error.output:
            print(error.output, file=sys.stderr)
        raise SystemExit(f"Android Maven verification failed: {error}") from error


if __name__ == "__main__":
    main()
