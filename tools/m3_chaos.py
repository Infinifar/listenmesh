#!/usr/bin/env python3
"""Exercise native QUIC recovery with two recorded PipeWire outputs on loopback."""

import argparse
from bisect import bisect_left
from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import wave

from m1_audio import (
    SAMPLE_RATE, SKEW_LIMIT_MS, compare_markers, decode_tone, detect_markers, make_fixture, read_pcm, tone,
)


CHANNELS = ("front-left", "front-right", "front-center")
FRAME_BYTES = 2 * len(CHANNELS)
EXPECTED_MARKERS = range(4, 85)
EVENT_TONES = {"host_sigkill": 3, "link_blackhole": 13, "server_restart": 23}
MARKER_THRESHOLD = 1800
SILENCE_THRESHOLD = 128
SILENCE_LIMIT_MS = 10
RECOVERY_LIMIT_SECONDS = 10


def stop_process(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def wait_log(player, pattern, deadline, offset=0, *, match_filter=None):
    process, log = player
    while time.monotonic() < deadline:
        for match in re.finditer(pattern, log.read_text()[offset:]):
            if match_filter is None or match_filter(match):
                return match
        if process.poll() is not None:
            break
        time.sleep(0.04)
    raise AssertionError(f"{log.name} did not match {pattern!r}\n{log.read_text()[-800:]}")


def wait_deputy(players, deadline, offsets):
    while time.monotonic() < deadline:
        for index, ((process, log), offset) in enumerate(zip(players, offsets, strict=True)):
            if process.poll() is not None:
                raise AssertionError(f"{log.name} stopped\n{log.read_text()[-800:]}")
            if re.search(r"position_ms=\d+.*host=true", log.read_text()[offset:]):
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


def observe_capture(raw, origin, stopped, observations):
    while not stopped.is_set():
        frames = raw.stat().st_size // FRAME_BYTES
        observed_at = time.monotonic() - origin
        if not observations or frames > observations[-1][0]:
            observations.append((frames, observed_at))
        stopped.wait(0.025)


def event_cues(samples, rate):
    cues = []
    last_active = -rate
    for frame, sample in enumerate(samples):
        if abs(sample) >= MARKER_THRESHOLD:
            if frame - last_active > rate // 4:
                steady = samples[frame + rate // 100:frame + rate * 65 // 1000]
                cues.append((decode_tone(steady, rate), frame))
            last_active = frame
    return cues


def verify_continuity(samples, rate, lane):
    longest = 0
    silent = 0
    for sample in samples:
        if abs(sample) < SILENCE_THRESHOLD:
            silent += 1
            longest = max(longest, silent)
        else:
            silent = 0
    milliseconds = longest * 1000 / rate
    if milliseconds >= SILENCE_LIMIT_MS:
        raise AssertionError(f"Player {lane} went silent for {milliseconds:.3f} ms")
    return milliseconds


def verify_event(name, began, cue, lanes, rate, observations):
    cue_observation = bisect_left(observations, cue + 1, key=lambda point: point[0])
    if cue_observation == len(observations) or observations[cue_observation][1] < began:
        raise ValueError(f"{name}: recorded cue does not match the fault time")
    left, right = lanes
    for marker in sorted(left.keys() & right.keys()):
        if min(left[marker], right[marker]) <= cue:
            continue
        skew = abs(left[marker] - right[marker]) * 1000 / rate
        if skew >= SKEW_LIMIT_MS:
            continue
        # Include all samples used to decode the marker. The file observation
        # is an upper bound on when both outputs played it.
        end = max(left[marker], right[marker]) + rate // 4
        index = bisect_left(observations, end, key=lambda point: point[0])
        if index != len(observations):
            elapsed = observations[index][1] - began
            if 0 <= elapsed <= RECOVERY_LIMIT_SECONDS:
                return marker, elapsed, skew
        raise AssertionError(f"{name}: no aligned marker captured within {RECOVERY_LIMIT_SECONDS} s")
    raise AssertionError(f"{name}: no aligned marker after the recorded event cue")


def validate_timing(timing, cues, frames, shared_start, shared_end):
    events = timing["events"]
    if (tuple(name for name, _ in events) != tuple(EVENT_TONES)
            or tuple(code for code, _ in cues) != tuple(EVENT_TONES.values())):
        raise ValueError("the recording and timing data must identify all three fault cues in order")
    times = [began for _, began in events]
    if (any(not math.isfinite(began) or began < 0 for began in times)
            or any(before >= after for before, after in zip(times, times[1:]))):
        raise ValueError("fault times must be finite, nonnegative and strictly increasing")
    if any(not shared_start <= cue < shared_end for _, cue in cues):
        raise ValueError("fault cues must fall inside the verified playback interval")

    observations = timing["capture_progress"]
    if (not observations or any(
        not isinstance(frame, int) or not 0 <= frame <= frames or not math.isfinite(at) or at < 0
        for frame, at in observations
    ) or any(
        before[0] >= after[0] or before[1] >= after[1]
        for before, after in zip(observations, observations[1:])
    )):
        raise ValueError("capture progress must advance in frame and time order within the recording")


def verify_playback(capture, timing):
    samples, rate = read_pcm(capture, len(CHANNELS))
    if rate != SAMPLE_RATE:
        raise ValueError(f"expected the recorded M3 sample rate of {SAMPLE_RATE} Hz")
    players = [samples[lane::len(CHANNELS)] for lane in range(2)]
    lanes = [detect_markers(track, rate, MARKER_THRESHOLD) for track in players]
    if compare_markers(*lanes, rate, EXPECTED_MARKERS, [EXPECTED_MARKERS.start]) != 0:
        raise AssertionError(f"Recorded skew reached {SKEW_LIMIT_MS} ms")
    lanes = [{marker: track[marker] for marker in EXPECTED_MARKERS} for track in lanes]
    cues = event_cues(samples[2::len(CHANNELS)], rate)
    shared_start = max(track[EXPECTED_MARKERS.start] for track in lanes)
    shared_end = min(track[EXPECTED_MARKERS[-1]] + rate // 4 for track in lanes)
    validate_timing(timing, cues, len(players[0]), shared_start, shared_end)
    error, lane, marker = max(
        (abs(markers[i + 1] - markers[i] - rate), lane, i)
        for lane, markers in enumerate(lanes)
        for i in EXPECTED_MARKERS[:-1]
    )
    print(
        f"Maximum inter-marker interval error {error * 1000 / rate:.3f} ms "
        f"on player {lane}, markers {marker}–{marker + 1}"
    )
    if error > rate // 100:
        raise AssertionError("A recorded marker interval deviated by more than 10 ms")
    for lane, (track, markers) in enumerate(zip(players, lanes, strict=True)):
        start = markers[EXPECTED_MARKERS.start]
        end = markers[EXPECTED_MARKERS[-1]] + rate // 4
        silence = verify_continuity(track[start:end], rate, lane)
        print(f"player={lane} longest_silence_ms={silence:.3f}")

    for (name, began), (_, cue) in zip(timing["events"], cues, strict=True):
        marker, elapsed, skew = verify_event(name, began, cue, lanes, rate, timing["capture_progress"])
        print(f"event={name} marker={marker} aligned_by_s={elapsed:.3f} abs_skew_ms={skew:.3f}")


def run_chaos(binary, output_dir=None):
    if output_dir is not None:
        output_dir.mkdir(parents=True)
    with ExitStack() as resources:
        directory = Path(resources.enter_context(tempfile.TemporaryDirectory(prefix="listenmesh-chaos-")))
        sink = f"listenmesh_chaos_{os.getpid()}"
        certificate = directory / "room.der"
        token = directory / "room.token"
        token.write_bytes(os.urandom(32))
        fixture = directory / "markers.wav"
        make_fixture(fixture, 110, continuous=True)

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
            "module-null-sink", f"sink_name={sink}", f"rate={SAMPLE_RATE}", f"channels={len(CHANNELS)}",
            f"channel_map={','.join(CHANNELS)}",
        )
        for lane, channel in enumerate(CHANNELS):
            load_module(
                "module-remap-sink", f"sink_name={sink}_{lane}", f"master={sink}",
                f"rate={SAMPLE_RATE}", "channels=1", "channel_map=mono",
                f"master_channel_map={channel}", "remix=no",
            )
        load_module("module-null-sink", f"sink_name={sink}_host", f"rate={SAMPLE_RATE}", "channels=2")
        raw = directory / "capture.raw"
        origin = time.monotonic()
        with raw.open("wb") as output:
            recorder = subprocess.Popen(
                ["parec", "--raw", f"--rate={SAMPLE_RATE}", "--format=s16le", f"--channels={len(CHANNELS)}",
                 f"--channel-map={','.join(CHANNELS)}",
                 f"--device={sink}.monitor", "--latency-msec=20"],
                stdout=output,
            )
        resources.callback(stop_process, recorder)
        timing = {"events": [], "capture_progress": []}
        observer_stopped = threading.Event()
        observer = threading.Thread(
            target=observe_capture, args=(raw, origin, observer_stopped, timing["capture_progress"]),
        )
        observer.start()

        def stop_observer():
            observer_stopped.set()
            observer.join()

        resources.callback(stop_observer)

        def record_event(name, action):
            began = time.monotonic()
            action()
            subprocess.run(
                ["paplay", "--raw", f"--rate={SAMPLE_RATE}", "--format=s16le", "--channels=1",
                 "--channel-map=mono", f"--device={sink}_2", "--latency-msec=20"],
                input=tone(EVENT_TONES[name]), check=True, timeout=3,
            )
            timing["events"].append((name, began - origin))
            return began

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
        # The fixture's first required marker starts a quarter second into its slot.
        fault_after_ms = (EXPECTED_MARKERS.start + 1) * 1000
        ready_by = time.monotonic() + 8
        for player in players:
            wait_log(
                player, r"\brendered_ms=(\d+)\b", ready_by,
                match_filter=lambda match: int(match[1]) >= fault_after_ms,
            )

        deputy_offsets = [len(log.read_text()) for _, log in players]
        killed_at = record_event("host_sigkill", host[0].kill)
        if host[0].wait(timeout=3) != -signal.SIGKILL:
            raise AssertionError("The host did not exit from the injected SIGKILL")
        deputy = wait_deputy(players, killed_at + 32, deputy_offsets)
        print(f"Player {deputy} took over {time.monotonic() - killed_at:.3f} s after SIGKILL", flush=True)

        time.sleep(2)
        outage_at = record_event("link_blackhole", blocked.set)
        time.sleep(max(0, outage_at + 6.1 - time.monotonic()))
        link_offset = len(players[1][1].read_text())
        blocked.clear()
        wait_log(players[1], r"(?m)^reconnected=", outage_at + RECOVERY_LIMIT_SECONDS, link_offset)
        print(f"Blackholed player returned {time.monotonic() - outage_at:.3f} s after the link cut", flush=True)
        time.sleep(4)

        offsets = [len(log.read_text()) for _, log in players]
        restart_at = record_event("server_restart", server[0].terminate)
        if server[0].wait(timeout=5) != 0:
            raise AssertionError(server[1].read_text())
        time.sleep(1.2)
        server = start("replacement", "serve", target, *server_args)
        wait_log(server, r"listening=", restart_at + RECOVERY_LIMIT_SECONDS)
        if certificate.read_bytes() != pinned:
            raise AssertionError("Restart changed the server certificate")
        reconnected = r"(?m)^reconnected=[^\n]*\n(?:[^\n]*\n)*?"
        for lane, (player, offset) in enumerate(zip(players, offsets, strict=True)):
            role = str(lane == deputy).lower()
            wait_log(
                player, reconnected + rf"position_ms=\d+.*host={role}",
                restart_at + RECOVERY_LIMIT_SECONDS, offset,
            )
        print(f"Both players returned with their original roles {time.monotonic() - restart_at:.3f} s after SIGTERM", flush=True)
        for player, offset in zip(players, offsets, strict=True):
            wait_log(player, reconnected + r"position_ms=\d+.*members=2", restart_at + 39, offset)
        if players[1][0].wait(timeout=48) != 0:
            raise AssertionError(players[1][1].read_text())

        stop_process(recorder)
        stop_observer()
        data = raw.read_bytes()
        if len(data) % FRAME_BYTES:
            raise AssertionError("Recorder ended with an incomplete audio frame")
        capture = (output_dir or directory) / "capture.wav"
        with wave.open(str(capture), "wb") as output:
            output.setparams((len(CHANNELS), 2, SAMPLE_RATE, 0, "NONE", ""))
            output.writeframes(data)
        if output_dir is not None:
            (output_dir / "timing.json").write_text(json.dumps(timing) + "\n")
        verify_playback(capture, timing)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/debug/lmp")
    evidence = parser.add_mutually_exclusive_group()
    evidence.add_argument("--output-dir", type=Path, help="save the recording and timing data in a new directory")
    evidence.add_argument("--verify-capture", type=Path, help="verify a saved recording and timing data")
    args = parser.parse_args()
    try:
        if args.verify_capture is None:
            run_chaos(args.binary.resolve(), args.output_dir)
        else:
            timing = json.loads((args.verify_capture / "timing.json").read_text())
            verify_playback(args.verify_capture / "capture.wav", timing)
    except (OSError, ValueError, TypeError, KeyError, AssertionError, EOFError, wave.Error, subprocess.SubprocessError) as error:
        print(f"M3 chaos run failed\n{error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
