#!/usr/bin/env python3
"""Generate identifiable WAV markers and compare a two-channel M1 recording."""

import argparse
import array
import math
import statistics
import sys
import wave
from pathlib import Path

SAMPLE_RATE = 48_000
CODE_COUNT = 32
BASE_HZ = 500
STEP_HZ = 27
SKEW_LIMIT_MS = 50


def tone(code):
    frames = SAMPLE_RATE * 80 // 1000
    attack = SAMPLE_RATE * 4 // 1000
    phase_step = math.tau * (BASE_HZ + STEP_HZ * code) / SAMPLE_RATE
    samples = array.array("h", (
        round(12_000 * min(1, i / attack, (frames - i) / attack) * math.sin(phase_step * i))
        for i in range(frames)
    ))
    if sys.byteorder != "little":
        samples.byteswap()
    return samples.tobytes()


def make_fixture(path, seconds):
    if not 1 <= seconds <= CODE_COUNT**2:
        raise ValueError(f"fixture duration must be 1–{CODE_COUNT**2} seconds")
    tones = [tone(code) for code in range(CODE_COUNT)]
    prefix = bytes(2 * (SAMPLE_RATE // 4))
    gap = bytes(2 * (SAMPLE_RATE // 100))
    suffix = bytes(2 * SAMPLE_RATE - len(prefix) - len(gap) - 2 * len(tones[0]))
    with path.open("xb") as output, wave.open(output, "wb") as wav:
        wav.setparams((1, 2, SAMPLE_RATE, seconds * SAMPLE_RATE, "NONE", ""))
        for marker in range(seconds):
            high, low = divmod(marker, CODE_COUNT)
            wav.writeframesraw(prefix + tones[low] + gap + tones[high] + suffix)


def decode_tone(samples, rate):
    crossings = [i for i in range(1, len(samples)) if samples[i - 1] < 0 <= samples[i]]
    if len(crossings) < 10:
        return None
    periods = [b - a for a, b in zip(crossings, crossings[1:])]
    typical = statistics.median(periods)
    whole_cycles = [period for period in periods if abs(period - typical) <= typical / 10]
    if len(whole_cycles) < 0.9 * len(periods):
        return None
    frequency = rate * len(whole_cycles) / sum(whole_cycles)
    code = round((frequency - BASE_HZ) / STEP_HZ)
    if 0 <= code < CODE_COUNT and abs(frequency - BASE_HZ - STEP_HZ * code) <= 12:
        return code
    return None


def detect_markers(samples, rate, threshold):
    starts = {}
    # Use the steady portion of each of the two tones for identification.
    low_start, low_end, high_start, high_end = (rate * ms // 1000 for ms in (10, 65, 100, 155))
    i = 0
    while i + high_end < len(samples):
        if abs(samples[i]) < threshold:
            i += 1
            continue
        low = decode_tone(samples[i + low_start:i + low_end], rate)
        high = decode_tone(samples[i + high_start:i + high_end], rate)
        if low is None or high is None:
            i += rate // 50
            continue
        marker = low + CODE_COUNT * high
        if marker in starts:
            raise ValueError(f"marker {marker} occurs more than once in one channel")
        starts[marker] = i
        i += rate // 2
    return starts


def marker_range(text):
    try:
        start, end = (int(value) for value in text.split(":"))
        if 0 <= start <= end < CODE_COUNT**2:
            return range(start, end + 1)
    except ValueError:
        pass
    raise argparse.ArgumentTypeError(f"expected an inclusive START:END range within 0–{CODE_COUNT**2 - 1}")


def read_stereo(path):
    with wave.open(str(path), "rb") as wav:
        rate = wav.getframerate()
        if wav.getnchannels() != 2 or wav.getsampwidth() != 2 or rate < 44_100:
            raise ValueError("expected a stereo 16-bit PCM capture at 44.1 kHz or higher")
        samples = array.array("h", wav.readframes(wav.getnframes()))
        if len(samples) != 2 * wav.getnframes():
            raise ValueError("capture is truncated")
        if sys.byteorder != "little":
            samples.byteswap()
        return samples, rate


def compare(path, ranges, threshold):
    if not 1 <= threshold <= 32_767:
        raise ValueError("threshold must be between 1 and 32767")
    expected = [marker for interval in ranges for marker in interval]
    if expected != sorted(set(expected)):
        raise ValueError("expected marker ranges must be disjoint and in playback order")
    samples, rate = read_stereo(path)
    left = detect_markers(samples[::2], rate, threshold)
    right = detect_markers(samples[1::2], rate, threshold)
    expected_set = set(expected)
    window = set(range(expected[0], expected[-1] + 1))
    for label, track in [("left", left), ("right", right)]:
        missing = sorted(expected_set - track.keys())
        unexpected = sorted((track.keys() & window) - expected_set)
        if missing or unexpected:
            raise ValueError(f"{label} channel has missing markers {missing} and unexpected markers {unexpected}")
        onsets = [track[marker] for marker in expected]
        if onsets != sorted(onsets):
            raise ValueError(f"{label} channel markers are out of playback order")

    def skew_ms(marker):
        return (right[marker] - left[marker]) * 1000 / rate

    worst = max(expected, key=lambda marker: abs(skew_ms(marker)))
    skew = abs(skew_ms(worst))
    print(f"paired_markers={len(expected)} max_abs_skew_ms={skew:.3f} worst_marker={worst}")
    for interval in ranges:
        first = interval.start
        print(
            f"marker={first} left_at_seconds={left[first] / rate:.6f} "
            f"right_at_seconds={right[first] / rate:.6f} signed_skew_ms={skew_ms(first):.3f}"
        )
    return 0 if skew < SKEW_LIMIT_MS else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    make = commands.add_parser("make-fixture", help="write a mono PCM WAV with one coded marker per second")
    make.add_argument("path", type=Path)
    make.add_argument("--seconds", type=int, default=675)
    check = commands.add_parser("compare", help="measure shared markers in a single stereo recording")
    check.add_argument("path", type=Path)
    check.add_argument("--expect", type=marker_range, action="append", required=True, metavar="START:END")
    check.add_argument("--threshold", type=int, default=1800, help="absolute sample amplitude for marker onset")
    args = parser.parse_args()
    try:
        if args.command == "make-fixture":
            make_fixture(args.path, args.seconds)
            return 0
        return compare(args.path, args.expect, args.threshold)
    except (OSError, ValueError, EOFError, wave.Error) as error:
        print(f"m1_audio: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
