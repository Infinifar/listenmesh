#!/usr/bin/env python3
"""Generate identifiable WAV markers and compare a two-channel recording."""

import argparse
import array
import math
import statistics
import sys
import wave
from pathlib import Path

SAMPLE_RATE = 48_000
PILOT_HZ = 200
CODE_COUNT = 32
MARKER_COUNT = CODE_COUNT**3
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


def make_fixture(path, seconds, *, continuous=False):
    if not 1 <= seconds <= MARKER_COUNT:
        raise ValueError(f"fixture duration must be 1–{MARKER_COUNT} seconds")
    tones = [tone(code) for code in range(CODE_COUNT)]
    background = bytes(2 * SAMPLE_RATE)
    if continuous:
        period = SAMPLE_RATE // PILOT_HZ
        # Keep the background below the coded-marker detection threshold.
        pilot = array.array("h", (round(700 * math.sin(math.tau * i / period)) for i in range(period)))
        if sys.byteorder != "little":
            pilot.byteswap()
        background = pilot.tobytes() * PILOT_HZ
    prefix = background[:2 * (SAMPLE_RATE // 4)]
    gap = background[:2 * (SAMPLE_RATE // 100)]
    suffix = background[:2 * SAMPLE_RATE - len(prefix) - len(gap) - 2 * len(tones[0])]
    with path.open("xb") as output, wave.open(output, "wb") as wav:
        wav.setparams((1, 2, SAMPLE_RATE, seconds * SAMPLE_RATE, "NONE", ""))
        for marker in range(seconds):
            upper, low = divmod(marker, CODE_COUNT)
            high, middle = divmod(upper, CODE_COUNT)
            # Keep the original two-tone encoding for existing short fixtures.
            extra = gap + tones[high] if high else b""
            wav.writeframesraw(prefix + tones[low] + gap + tones[middle] + extra + suffix[len(extra):])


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
    # Use the steady portion of each tone for identification.
    low_start, low_end, mid_start, mid_end, high_start, high_end = (
        rate * ms // 1000 for ms in (10, 65, 100, 155, 190, 245)
    )
    i = 0
    while i + mid_end < len(samples):
        if abs(samples[i]) < threshold:
            i += 1
            continue
        low = decode_tone(samples[i + low_start:i + low_end], rate)
        middle = decode_tone(samples[i + mid_start:i + mid_end], rate)
        if low is None or middle is None:
            i += rate // 50
            continue
        high = decode_tone(samples[i + high_start:i + high_end], rate) or 0
        marker = low + CODE_COUNT * (middle + CODE_COUNT * high)
        if marker in starts:
            raise ValueError(f"decoded marker {marker} at both {starts[marker] / rate:.6f} s and {i / rate:.6f} s")
        starts[marker] = i
        i += rate // 2
    return starts


def marker_range(text):
    try:
        start, end = (int(value) for value in text.split(":"))
        if 0 <= start <= end < MARKER_COUNT:
            return range(start, end + 1)
    except ValueError:
        pass
    raise argparse.ArgumentTypeError(f"expected an inclusive START:END range within 0–{MARKER_COUNT - 1}")


def read_pcm(path, channels):
    with wave.open(str(path), "rb") as wav:
        rate = wav.getframerate()
        if wav.getnchannels() != channels or wav.getsampwidth() != 2 or rate < 44_100:
            layout = "stereo" if channels == 2 else f"{channels}-channel"
            raise ValueError(f"expected a {layout} 16-bit PCM capture at 44.1 kHz or higher")
        samples = array.array("h", wav.readframes(wav.getnframes()))
        if len(samples) != channels * wav.getnframes():
            raise ValueError("capture is truncated")
        if sys.byteorder != "little":
            samples.byteswap()
        return samples, rate


def read_stereo(path):
    return read_pcm(path, 2)


def read_stereo_markers(path, threshold):
    if not 1 <= threshold <= 32_767:
        raise ValueError("threshold must be between 1 and 32767")
    samples, rate = read_stereo(path)
    view = memoryview(samples)
    tracks = []
    for lane, label in enumerate(("left", "right")):
        try:
            tracks.append(detect_markers(view[lane::2], rate, threshold))
        except ValueError as error:
            raise ValueError(f"{label} channel {error}") from error
    left, right = tracks
    return samples, rate, left, right


def longest_quiet_run(samples, threshold):
    best_start = longest = quiet = 0
    for frame, sample in enumerate(samples):
        if abs(sample) < threshold:
            quiet += 1
            if quiet > longest:
                best_start, longest = frame + 1 - quiet, quiet
        else:
            quiet = 0
    return best_start, longest


def compare(path, ranges, threshold, p95_limit_ms):
    if p95_limit_ms is not None and (not math.isfinite(p95_limit_ms) or p95_limit_ms <= 0):
        raise ValueError("P95 limit must be finite and positive")
    expected = [marker for interval in ranges for marker in interval]
    if not expected or expected != sorted(set(expected)):
        raise ValueError("expected marker ranges must be disjoint and in playback order")
    _, rate, left, right = read_stereo_markers(path, threshold)
    return compare_markers(left, right, rate, expected, (interval.start for interval in ranges), p95_limit_ms)


def compare_markers(left, right, rate, expected, report_starts, p95_limit_ms=None):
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
    signed = [skew_ms(marker) for marker in expected]
    absolute = sorted(map(abs, signed))
    p95 = absolute[math.ceil(0.95 * len(absolute)) - 1]
    print(
        f"paired_markers={len(expected)} max_abs_skew_ms={skew:.3f} worst_marker={worst} "
        f"p95_abs_skew_ms={p95:.3f} median_signed_skew_ms={statistics.median(signed):.3f}"
    )
    for first in report_starts:
        print(
            f"marker={first} left_at_seconds={left[first] / rate:.6f} "
            f"right_at_seconds={right[first] / rate:.6f} signed_skew_ms={skew_ms(first):.3f}"
        )
    passed = skew < SKEW_LIMIT_MS if p95_limit_ms is None else p95 < p95_limit_ms
    return 0 if passed else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    make = commands.add_parser("make-fixture", help="write a mono PCM WAV with one coded marker per second")
    make.add_argument("path", type=Path)
    make.add_argument("--seconds", type=int, default=675)
    make.add_argument("--continuous", action="store_true", help="add a quiet 200 Hz reference tone")
    check = commands.add_parser("compare", help="measure shared markers in a single stereo recording")
    check.add_argument("path", type=Path)
    check.add_argument("--expect", type=marker_range, action="append", required=True, metavar="START:END")
    check.add_argument("--threshold", type=int, default=1800, help="absolute sample amplitude for marker onset")
    check.add_argument("--p95-limit-ms", type=float, help="apply a strict P95 limit to the absolute skew")
    args = parser.parse_args()
    try:
        if args.command == "make-fixture":
            make_fixture(args.path, args.seconds, continuous=args.continuous)
            return 0
        return compare(args.path, args.expect, args.threshold, args.p95_limit_ms)
    except (OSError, ValueError, EOFError, wave.Error) as error:
        print(f"m1_audio: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
