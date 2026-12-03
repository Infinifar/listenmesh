#!/usr/bin/env python3
"""Check the numeric M2 targets from a recording, metrics scrapes and client logs."""

import argparse
from decimal import Decimal, InvalidOperation
import json
from pathlib import Path
import re
import sys
import wave

from m1_audio import MARKER_COUNT, PILOT_HZ, compare_markers, longest_quiet_run, read_stereo_markers


MARKERS = 1800
P95_LIMIT_MS = 15
SLEW_LIMIT_PPM = 5000
REFERENCE_THRESHOLD = 128
HISTOGRAM = re.compile(r"listenmesh_abs_drift_ms_(bucket|count)\{(.*)\}\s+(\S+)")
LABEL = re.compile(r'([a-zA-Z_][a-zA-Z_0-9]*)=("(?:[^"\\]|\\.)*")')
PPM = r"(-?\d+(?:\.\d+)?)"
RATES = rf"resampled_blocks=(\d+) slew_min_ppm={PPM} slew_max_ppm={PPM}"
STATUS = re.compile(
    rf"^position_ms=[^\n]* rendered_ms=(\d+) expected_ms=\d+ playback_at_ns=\d+ {RATES}$",
    re.MULTILINE,
)
SUMMARY = re.compile(rf"^audio_summary {RATES}$", re.MULTILINE)


def histogram(scrape, room):
    buckets = {}
    count = None
    for line in scrape.split("\n"):
        if not (row := HISTOGRAM.fullmatch(line.removesuffix("\r"))):
            continue
        metric, raw_labels, raw_count = row.groups()
        labels = {key: json.loads(value, strict=False) for key, value in LABEL.findall(raw_labels)}
        if labels.get("room") != room or labels.get("profile") != "control-only":
            continue
        number = Decimal(raw_count)
        if not number.is_finite() or number < 0 or number != number.to_integral_value():
            raise ValueError("invalid canary histogram counters")
        if metric == "count":
            if count is not None:
                raise ValueError("duplicate canary histogram counter")
            count = int(number)
        else:
            if "le" not in labels:
                raise ValueError("canary histogram bucket has no upper bound")
            bound = Decimal(labels["le"])
            if bound.is_nan() or bound < 0 or bound in buckets:
                raise ValueError("invalid or duplicate canary histogram bucket")
            buckets[bound] = int(number)
    if count is None or Decimal(14) not in buckets or buckets.get(Decimal("Infinity")) != count:
        raise ValueError(f"missing or incomplete canary histogram for room {room!r}")
    ordered = [buckets[bound] for bound in sorted(buckets)]
    if ordered != sorted(ordered):
        raise ValueError("inconsistent canary histogram counters")
    return buckets


def canary_stats(before, after, room):
    first, last = histogram(before, room), histogram(after, room)
    if first.keys() != last.keys():
        raise ValueError("canary histogram bucket boundaries changed")
    bounds = sorted(first)
    counts = [last[bound] - first[bound] for bound in bounds]
    if counts[0] < 0 or counts != sorted(counts) or counts[-1] == 0:
        raise ValueError("canary histogram counters did not record a valid measurement window")
    total = counts[-1]
    rank = (95 * total + 99) // 100
    below = counts[bounds.index(14)]
    if below < rank:
        raise ValueError(f"canary P95 did not pass {P95_LIMIT_MS} ms with {total} samples")
    upper = next(bound for bound, count in zip(bounds, counts, strict=True) if count >= rank)
    return total, below, upper


def resampling_stats(log, first_marker):
    summaries = list(SUMMARY.finditer(log))
    if len(summaries) != 1:
        raise ValueError("expected one final audio_summary in each client log")
    summary = summaries[0]
    raw_blocks, raw_low, raw_high = summary.groups()
    blocks, low, high = int(raw_blocks), Decimal(raw_low), Decimal(raw_high)
    if blocks == 0 or low > high:
        raise ValueError("final resampling summary contains no valid audio blocks")
    if low < -SLEW_LIMIT_PPM or high > SLEW_LIMIT_PPM:
        raise ValueError(f"the applied playback rate exceeded {SLEW_LIMIT_PPM} ppm")

    statuses = list(STATUS.finditer(log))
    start_ms = first_marker * 1000 + 250
    end_ms = (first_marker + MARKERS) * 1000
    if not statuses or int(statuses[0][1]) > start_ms or int(statuses[-1][1]) < end_ms:
        raise ValueError("client rendered positions do not bracket the full marker window")
    if statuses[-1].end() > summary.start():
        raise ValueError("expected the final resampling summary after the status records")

    previous_blocks, previous_low, previous_high = 0, Decimal(0), Decimal(0)
    for status in statuses:
        _, sample_blocks, sample_low, sample_high = status.groups()
        current_blocks = int(sample_blocks)
        current_low, current_high = Decimal(sample_low), Decimal(sample_high)
        if not (
            current_blocks > 0 and previous_blocks <= current_blocks <= blocks
            and low <= current_low <= previous_low <= previous_high <= current_high <= high
        ):
            raise ValueError("client status and final resampling statistics must be cumulative")
        previous_blocks, previous_low, previous_high = current_blocks, current_low, current_high
    return blocks, low, high


def check_recording(path, markers, threshold, *, check_continuity=False):
    samples, rate, left, right = read_stereo_markers(path, threshold)
    if compare_markers(left, right, rate, markers, [markers[0]], P95_LIMIT_MS) != 0:
        raise ValueError(f"recorded playback P95 reached {P95_LIMIT_MS} ms")
    if not check_continuity:
        return

    view = memoryview(samples)
    failures = []
    for lane, (label, onsets) in enumerate((("host", left), ("guest", right))):
        start = onsets[markers[0]]
        end = max(start + len(markers) * rate, onsets[markers[-1]] + rate // 4)
        if end > len(view) // 2:
            raise ValueError(f"{label} recording ends before the full continuity window")
        offset, frames = longest_quiet_run(view[lane + start * 2:lane + end * 2:2], REFERENCE_THRESHOLD)
        duration_ms = frames * 1000 / rate
        at_seconds = (start + offset) / rate
        print(f"{label} longest_low_level_ms={duration_ms:.3f} at_seconds={at_seconds:.6f}")
        if frames * PILOT_HZ >= rate:
            failures.append(f"{label} recording stayed below the reference threshold for {duration_ms:.3f} ms")
    if failures:
        raise ValueError(" and ".join(failures))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("--room", required=True)
    parser.add_argument("--metrics-before", required=True, type=Path)
    parser.add_argument("--metrics-after", required=True, type=Path)
    parser.add_argument("--host-log", required=True, type=Path)
    parser.add_argument("--guest-log", required=True, type=Path)
    parser.add_argument("--first-marker", type=int, default=41)
    parser.add_argument("--threshold", type=int, default=1800)
    parser.add_argument("--check-continuity", action="store_true", help="check a capture of the continuous fixture")
    args = parser.parse_args()
    if not 0 <= args.first_marker <= MARKER_COUNT - MARKERS:
        parser.error(f"--first-marker must leave room for {MARKERS} markers")
    if args.host_log.resolve() == args.guest_log.resolve():
        parser.error("the two playback logs must be separate files")
    try:
        total, below, upper = canary_stats(
            args.metrics_before.read_bytes().decode("utf-8"),
            args.metrics_after.read_bytes().decode("utf-8"),
            args.room,
        )
        print(f"canary_samples={total} canary_below_15_ms={below} canary_p95_upper_ms={upper}")
        for label, path in (("host", args.host_log), ("guest", args.guest_log)):
            blocks, low, high = resampling_stats(path.read_text(encoding="utf-8"), args.first_marker)
            print(f"{label} resampled_blocks={blocks} slew_min_ppm={low} slew_max_ppm={high}")
        markers = range(args.first_marker, args.first_marker + MARKERS)
        check_recording(args.capture, markers, args.threshold, check_continuity=args.check_continuity)
    except (OSError, ValueError, InvalidOperation, EOFError, wave.Error) as error:
        print(f"m2_check: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
