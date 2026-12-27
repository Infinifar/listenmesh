"""Interoperate over WSS between two Android emulators and a local ListenMesh CLI."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import re
import subprocess
import sys
from threading import Barrier
from time import monotonic, sleep

from room_music import music_server

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
try:
    from route_fixture import route_fixture
finally:
    sys.path.pop(0)


def certificate(work):
    # The SDK consumer pins the temporary public certificate. Never copy the key.
    subprocess.run([
        "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
        "-nodes", "-days", "1", "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
        "-keyout", work / "key.pem", "-out", work / "room.pem",
    ], check=True, timeout=20)


def exercise(cli, devices, apk, package, work, output, env, background):
    # Repeat with the original guest hosting. Only let the other player
    # join once the host is already rendering the incomplete first stream.
    late = output / "late"
    late.mkdir(exist_ok=True)
    cert, key = work / "room.pem", work / "key.pem"
    with route_fixture(cert, key, 4014) as wrong, route_fixture(cert, key, 4015) as unavailable:
        routes = {"19445": wrong, "19446": unavailable}
        guest = session(cli, devices, apk, package, work, output, env, background, routes=routes)
        if session(cli, devices, apk, package, work, late, env, background, guest, routes=routes) == guest:
            raise ValueError("The players did not exchange host and guest roles")
        print("Both Android connectors handled WSS 4014 and 4015 before admission", flush=True)


@contextmanager
def room_service(cli, work, output, env, background, *, room, state):
    token = work / "token"
    token.write_bytes(bytes([7]) * 32)
    command = [cli, "serve-web", "127.0.0.1:0", room, "https://player.example",
               work / "room.pem", work / "key.pem", "--state-dir", work / state,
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
        yield port


def session(cli, devices, apk, package, work, output, env, background, solo=None, *, routes=None):
    with room_service(cli, work, output, env, background,
                      room="pair/β", state="late-state" if solo else "room-state") as port:
        with music_server(env.get("NAVIDROME_BIN")) as (music_port, catalog):
            # Do not consume the stream's withheld-tail budget installing
            # the guest. Both APKs and their reverse tunnels must be ready.
            installed = Barrier(2, timeout=90)

            def run(adb):
                def before_start():
                    installed.wait()
                    if solo is not None and adb != solo and not catalog.first_play.wait(35):
                        raise ValueError("Host did not start playback before late join")

                try:
                    return run_device(adb, apk, package, port, output, env, music_port,
                                      adb == solo, before_start=before_start, routes=routes)
                except BaseException:
                    installed.abort()
                    raise

            with ThreadPoolExecutor(max_workers=2) as pool:
                first, second = pool.map(run, devices)
            catalog.verify()
            backend = "Navidrome" if catalog.upstream else "Fixture"
            print(f"{backend} dual-account streams, withheld tails, byte range and access checks passed")
        if {first[0], second[0]} != {"host", "guest"} or abs(first[1] - second[1]) > 250:
            raise ValueError(f"Room roles or paused positions disagree: {first}, {second}")
        if any((role == "guest") != (recovered > 0) for role, _, recovered in (first, second)):
            raise ValueError(f"Guest failed to recover: {first}, {second}")
        mode = "late join" if solo else "joint start"
        print(f"Paired WSS playback and seek passed, MediaPlayer {first}, ExoPlayer {second} (role, paused ms, recovery ms), "
              f"{mode}, natural end and repeated track", flush=True)
        return devices[0] if first[0] == "guest" else devices[1]


def run_device(adb, apk, package, port, output, env, music_port, solo=False, *, before_start=None, routes=None):
    log = output / f"pair-{adb[-1]}.log"
    with log.open("w", encoding="utf-8") as stream:
        def device(*args, timeout=90):
            subprocess.run([*adb, *args], env=env, stdout=stream, stderr=subprocess.STDOUT,
                           check=True, timeout=timeout)

        forwards = {"19443": port, "19444": music_port, **(routes or {})}
        device("install", "--abi", "x86_64", apk)
        try:
            for local, remote in forwards.items():
                device("reverse", f"tcp:{local}", f"tcp:{remote}")
            if before_start:
                before_start()
            device("shell", "am", "instrument", "-w", "-e", "pair", "solo" if solo else "true",
                   f"{package}/.SdkInstrumentation")
            report = log.read_text(encoding="utf-8")
            completed = re.search(r"INSTRUMENTATION_RESULT: pair=(host|guest) (\d+) (\d+)", report)
            if not completed or "INSTRUMENTATION_CODE: -1" not in report.splitlines():
                raise ValueError(f"Room pair verification failed on {adb[-1]}:\n{report}")
            return completed[1], int(completed[2]), int(completed[3])
        finally:
            # Try every cleanup operation even when a device goes offline.
            cleanup = [(("reverse", "--remove", f"tcp:{local}"), 15) for local in forwards]
            for args, timeout in [*cleanup, (("uninstall", package), 30)]:
                try:
                    device(*args, timeout=timeout)
                except (OSError, subprocess.SubprocessError) as error:
                    print(f"ADB cleanup failed on {adb[-1]}: {error}", file=sys.stderr)
