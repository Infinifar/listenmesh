#!/usr/bin/env python3
"""Exercise native QUIC recovery with two recorded PipeWire outputs on loopback."""

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import wave

from m1_audio import compare, detect_markers, make_fixture, read_stereo


def stop_process(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def wait_log(player, pattern, deadline, offset=0):
    process, log = player
    while time.monotonic() < deadline:
        if match := re.search(pattern, log.read_text()[offset:]):
            return match
        if process.poll() is not None:
            break
        time.sleep(0.04)
    raise AssertionError(f"{log.name} did not match {pattern!r}\n{log.read_text()[-800:]}")


def wait_deputy(players, deadline):
    while time.monotonic() < deadline:
        for index, (process, log) in enumerate(players):
            if process.poll() is not None:
                raise AssertionError(f"{log.name} stopped\n{log.read_text()[-800:]}")
            if re.search(r"position_ms=\d+.*host=true", log.read_text()):
                return index
        time.sleep(0.04)
    raise AssertionError("The room did not elect a deputy")


def relay_packets(proxy, upstream, blocked, stopped):
    downstream = None
    while not stopped.is_set():
        try:
            packet, source = proxy.recvfrom(65_535)
        except TimeoutError:
            continue
        if blocked.is_set():
            continue
        if source == upstream:
            if downstream is not None:
                proxy.sendto(packet, downstream)
        else:
            downstream = source
            proxy.sendto(packet, upstream)


def verify_playback(capture):
    expected = range(4, 85)
    threshold = 1800
    if compare(capture, [expected], threshold, None) != 0:
        raise AssertionError("Recorded skew reached 50 ms")
    samples, rate = read_stereo(capture)
    lanes = [detect_markers(samples[lane::2], rate, threshold) for lane in range(2)]
    error, lane, marker = max(
        (abs(markers[i + 1] - markers[i] - rate), lane, i)
        for lane, markers in enumerate(lanes)
        for i in expected[:-1]
    )
    print(
        f"Maximum inter-marker interval error {error * 1000 / rate:.3f} ms "
        f"on player {lane}, markers {marker}–{marker + 1}"
    )
    if error > rate // 100:
        raise AssertionError("A recorded marker interval deviated by more than 10 ms")


def run_chaos(binary):
    with ExitStack() as resources:
        directory = Path(resources.enter_context(tempfile.TemporaryDirectory(prefix="listenmesh-chaos-")))
        sink = f"listenmesh_chaos_{os.getpid()}"
        certificate = directory / "room.der"
        token = directory / "room.token"
        token.write_bytes(os.urandom(32))
        fixture = directory / "markers.wav"
        make_fixture(fixture, 110)

        def load_module(*args):
            module = subprocess.check_output(["pactl", "load-module", *args], text=True).strip()
            resources.callback(subprocess.run, ["pactl", "unload-module", module], check=True)

        def start(name, *args, node=None):
            log = directory / f"{name}.log"
            env = os.environ if node is None else dict(os.environ, PIPEWIRE_NODE=node)
            with log.open("w") as output:
                process = subprocess.Popen([binary, *args], env=env, stdout=output, stderr=subprocess.STDOUT)
            resources.callback(stop_process, process)
            return process, log

        load_module(
            "module-null-sink", f"sink_name={sink}", "rate=48000", "channels=2",
            "channel_map=front-left,front-right",
        )
        for lane, channel in enumerate(("front-left", "front-right")):
            load_module(
                "module-remap-sink", f"sink_name={sink}_{lane}", f"master={sink}",
                "rate=48000", "channels=1", "channel_map=mono",
                f"master_channel_map={channel}", "remix=no",
            )
        load_module("module-null-sink", f"sink_name={sink}_host", "rate=48000", "channels=2")
        raw = directory / "capture.raw"
        with raw.open("wb") as output:
            recorder = subprocess.Popen(
                ["parec", "--raw", "--rate=48000", "--format=s16le", "--channels=2",
                 f"--device={sink}.monitor", "--latency-msec=20"],
                stdout=output,
            )
        resources.callback(stop_process, recorder)
        time.sleep(0.4)

        common = ["chaos", "listenmesh.test", certificate, "--join-token-file", token]
        state = directory / "state"
        server_args = [*common, "--state-dir", state]
        server = start("server", "serve", "127.0.0.1:0", *server_args)
        target = wait_log(server, r"listening=(\S+)", time.monotonic() + 8).group(1)
        pinned = certificate.read_bytes()

        proxy = resources.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
        proxy.bind(("127.0.0.1", 0))
        proxy.settimeout(0.1)
        upstream = ("127.0.0.1", int(target.rsplit(":", 1)[1]))
        blocked, stopped = threading.Event(), threading.Event()
        forwarding = threading.Thread(target=relay_packets, args=(proxy, upstream, blocked, stopped))
        forwarding.start()

        def stop_forwarding():
            stopped.set()
            forwarding.join(timeout=1)

        resources.callback(stop_forwarding)
        host = start("host", "join", target, *common, "--audio", fixture, "--track", "fixture", node=f"{sink}_host")
        wait_log(host, r"position_ms=\d+", time.monotonic() + 8)
        players = []
        for lane, address in enumerate((target, f"127.0.0.1:{proxy.getsockname()[1]}")):
            player = start(
                f"player{lane}", "join", address, *common, "--audio", fixture,
                "--seconds", "90", node=f"{sink}_{lane}",
            )
            wait_log(player, r"position_ms=\d+", time.monotonic() + 8)
            players.append(player)
        time.sleep(4)

        host[0].kill()
        killed_at = time.monotonic()
        host[0].wait(timeout=3)
        deputy = wait_deputy(players, killed_at + 32)
        print(f"Player {deputy} took over {time.monotonic() - killed_at:.3f} s after SIGKILL", flush=True)

        time.sleep(2)
        outage_at = time.monotonic()
        blocked.set()
        time.sleep(6.1)
        blocked.clear()
        wait_log(players[1], r"reconnected=", outage_at + 10)
        print(f"Blackholed player returned {time.monotonic() - outage_at:.3f} s after the link cut", flush=True)
        time.sleep(4)

        offsets = [len(log.read_text()) for _, log in players]
        restart_at = time.monotonic()
        server[0].terminate()
        if server[0].wait(timeout=5) != 0:
            raise AssertionError(server[1].read_text())
        time.sleep(1.2)
        server = start("replacement", "serve", target, *server_args)
        wait_log(server, r"listening=", restart_at + 10)
        if certificate.read_bytes() != pinned:
            raise AssertionError("Restart changed the server certificate")
        for lane, (player, offset) in enumerate(zip(players, offsets, strict=True)):
            role = str(lane == deputy).lower()
            wait_log(
                player, rf"(?m)^reconnected=[^\n]*\n(?:[^\n]*\n)*?position_ms=\d+.*host={role}",
                restart_at + 10, offset,
            )
        print(f"Both players returned with their original roles {time.monotonic() - restart_at:.3f} s after SIGTERM", flush=True)
        for player, offset in zip(players, offsets, strict=True):
            wait_log(player, r"position_ms=\d+.*members=2", restart_at + 39, offset)
        if players[1][0].wait(timeout=48) != 0:
            raise AssertionError(players[1][1].read_text())

        stop_process(recorder)
        capture = directory / "capture.wav"
        with wave.open(str(capture), "wb") as output:
            output.setparams((2, 2, 48_000, 0, "NONE", ""))
            output.writeframes(raw.read_bytes())
        verify_playback(capture)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/debug/lmp")
    args = parser.parse_args()
    try:
        run_chaos(args.binary.resolve())
    except (OSError, ValueError, AssertionError, subprocess.SubprocessError) as error:
        print(f"M3 chaos run failed\n{error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
