#!/usr/bin/env python3
"""Recheck the saved shared-clock M1/M2 captures, player logs and canary metrics."""

import argparse
from contextlib import contextmanager
import gzip
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import wave

from m1_audio import PILOT_HZ, SKEW_LIMIT_MS, compare_markers, longest_quiet_run, read_stereo_markers
from m2_check import P95_LIMIT_MS, REFERENCE_THRESHOLD

M1_RANGES = (range(6, 22), range(22, 55), range(90, 654))


def check_timing(log):
    rows = [line for line in log.splitlines() if line.startswith("audio_timing ")]
    if len(rows) != 1:
        raise ValueError("expected one audio_timing report")
    fields = rows[0].split()

    def counter(name):
        values = [field.split("=", 1)[1] for field in fields if field.startswith(name + "=")]
        if len(values) != 1 or not re.fullmatch(r"[0-9]+", values[0]):
            raise ValueError(f"expected one valid {name} counter")
        return int(values[0])

    if counter("playing_callbacks") == 0:
        raise ValueError("no playing callbacks")
    if counter("output_xruns") != 0:
        raise ValueError("player reported nonzero output_xruns")
    return rows[0]


def check_m1(samples, rate, left, right):
    starts = [interval.start for interval in M1_RANGES]
    markers = [marker for interval in M1_RANGES for marker in interval]
    if compare_markers(left, right, rate, markers, starts, P95_LIMIT_MS):
        raise ValueError(f"M1 P95 reached {P95_LIMIT_MS} ms")
    if any(abs(right[key] - left[key]) * 1000 >= rate * SKEW_LIMIT_MS for key in markers):
        raise ValueError(f"M1 maximum skew reached {SKEW_LIMIT_MS} ms")
    if min(right) != starts[0]:
        raise ValueError("M1 guest did not start at marker 6")

    view = memoryview(samples)
    for lane, (label, track) in enumerate((("host", left), ("guest", right))):
        elapsed = track[22] - track[21]
        print(f"{label} pause_seconds={elapsed / rate - 1:.6f}")
        if abs(elapsed - 7 * rate) * 10 > rate:
            raise ValueError(f"{label} M1 pause outside 6 ± 0.1 seconds")
        for interval in M1_RANGES:
            first, last = interval[0], interval[-1]
            start, end = track[first], track[last] + rate // 4
            if end > len(view) // 2:
                raise ValueError(f"{label} M1 recording ends before marker {last} continuity window")
            offset, frames = longest_quiet_run(view[2 * start + lane:2 * end + lane:2], REFERENCE_THRESHOLD)
            print(f"{label} markers={first}:{last} longest_low_level_ms={frames * 1000 / rate:.3f} "
                  f"at_seconds={(start + offset) / rate:.6f}")
            if frames * PILOT_HZ >= rate:
                raise ValueError(f"{label} M1 pilot gap at markers {first}:{last}")


@contextmanager
def capture(directory, compressed):
    if not compressed:
        yield directory / "capture.wav"
        return
    with tempfile.TemporaryDirectory() as temporary:
        path = Path(temporary) / "capture.wav"
        with gzip.open(directory / "capture.wav.gz", "rb") as source, path.open("xb") as output:
            shutil.copyfileobj(source, output)
        yield path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="parent directory of m1/ and m2/")
    parser.add_argument("--compressed", action="store_true", help="read capture.wav.gz instead of capture.wav")
    args = parser.parse_args()
    try:
        for run in ("m1", "m2"):
            root = args.directory / run
            host, guest = root / "host.log", root / "guest.log"
            if host.samefile(guest):
                raise ValueError(f"{run} requires distinct host and guest logs")
            for path in (host, guest):
                print(f"{run}/{path.stem} {check_timing(path.read_text(encoding='utf-8'))}")
            with capture(root, args.compressed) as path:
                if run == "m1":
                    check_m1(*read_stereo_markers(path, 1800))
                else:
                    sys.stdout.flush()
                    subprocess.run([
                        sys.executable, "-B", Path(__file__).with_name("m2_check.py"), path,
                        "--room", "demo", "--first-marker", "41", "--check-continuity",
                        "--metrics-before", root / "metrics-before.txt", "--metrics-after", root / "metrics-after.txt",
                        "--host-log", host, "--guest-log", guest,
                    ], check=True)
    except (OSError, ValueError, EOFError, wave.Error, subprocess.CalledProcessError) as error:
        print(f"replay_playback: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
