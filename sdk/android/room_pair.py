"""Interoperate over WSS between two Android emulators and a local ListenMesh CLI."""

from concurrent.futures import ThreadPoolExecutor
import re
import subprocess
import sys
from time import monotonic, sleep


def certificate(work):
    # The SDK consumer pins the temporary public certificate. Never copy the key.
    subprocess.run([
        "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
        "-nodes", "-days", "1", "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
        "-keyout", work / "key.pem", "-out", work / "room.pem",
    ], check=True, timeout=20)


def exercise(cli, devices, apk, package, work, output, env, background):
    token = work / "token"
    token.write_bytes(bytes([7]) * 32)
    command = [cli, "serve-web", "127.0.0.1:0", "pair/β", "https://player.example",
               work / "room.pem", work / "key.pem", "--state-dir", work / "room-state",
               "--join-token-file", token, "--ws-only"]
    log = output / "pair-server.log"
    with background(command, log, env) as process:
        deadline = monotonic() + 20
        while True:
            match = re.search(rb"listening=127\.0\.0\.1:(\d+) ", log.read_bytes())
            if match:
                port = match[1].decode()
                break
            if process.poll() is not None or monotonic() > deadline:
                raise ValueError(f"Room fixture failed to start. See {log}")
            sleep(0.1)

        def run(adb):
            return run_device(adb, apk, package, port, output, env)

        with ThreadPoolExecutor(max_workers=2) as pool:
            first, second = pool.map(run, devices)
        if {first[0], second[0]} != {"host", "guest"} or abs(first[1] - second[1]) > 250:
            raise ValueError(f"Room roles or paused positions disagree: {first}, {second}")
        print(f"Paired WSS playback and seek passed, MediaPlayer {first}, ExoPlayer {second} (ms)")


def run_device(adb, apk, package, port, output, env):
    log = output / f"pair-{adb[-1]}.log"
    with log.open("w", encoding="utf-8") as stream:
        def device(*args, timeout=90):
            subprocess.run([*adb, *args], env=env, stdout=stream, stderr=subprocess.STDOUT,
                           check=True, timeout=timeout)

        device("install", "--abi", "x86_64", apk)
        try:
            device("reverse", "tcp:19443", f"tcp:{port}")
            device("shell", "am", "instrument", "-w", "-e", "pair", "true",
                   f"{package}/.SdkInstrumentation")
            report = log.read_text(encoding="utf-8")
            completed = re.search(r"INSTRUMENTATION_RESULT: pair=(host|guest) (\d+)", report)
            if not completed or "INSTRUMENTATION_CODE: -1" not in report.splitlines():
                raise ValueError(f"Room pair verification failed on {adb[-1]}:\n{report}")
            return completed[1], int(completed[2])
        finally:
            # A dead emulator can fail both cleanup commands. Keep the original
            # instrumentation failure and still attempt the second operation.
            for args, timeout in [(("reverse", "--remove", "tcp:19443"), 15), (("uninstall", package), 30)]:
                try:
                    device(*args, timeout=timeout)
                except (OSError, subprocess.SubprocessError) as error:
                    print(f"ADB cleanup failed on {adb[-1]}: {error}", file=sys.stderr)
