#!/usr/bin/env python3
"""Check the numeric gates for a saved M2 acceptance run."""

from decimal import Decimal
import json
import unittest

from m2_check import canary_stats, resampling_stats


def histogram(room, counts, bounds=("0", "14", "15", "+Inf")):
    quoted = json.dumps(room, ensure_ascii=False)
    lines = [
        f'listenmesh_abs_drift_ms_bucket{{le="{bound}",profile="control-only",room={quoted}}} {count}'
        for bound, count in zip(bounds, counts, strict=True)
    ]
    lines.append(f'listenmesh_abs_drift_ms_count{{room={quoted},profile="control-only"}} {counts[-1]}')
    return "\n".join(lines)


def status(position, blocks, low=-416, high=416):
    return (
        f'position_ms={position} members=2 track="markers" host=true rendered_ms={position} '
        f"expected_ms={position} playback_at_ns={position * 1_000_000} "
        f"resampled_blocks={blocks} slew_min_ppm={low} slew_max_ppm={high}"
    )


def log(*lines, blocks=350_000, low=-416, high=416):
    return "\n".join((
        *lines,
        f"audio_summary resampled_blocks={blocks} slew_min_ppm={low} slew_max_ppm={high}",
    ))


class M2CheckTests(unittest.TestCase):
    def test_uses_only_the_selected_rooms_histogram_delta(self):
        room = 'room "α" \\ lab\u2028'
        before = histogram(room, (1, 2, 2, 2))
        after = histogram(room, (2, 21, 22, 22))
        other_room = histogram("other", (0, 0, 100, 100))
        self.assertEqual(canary_stats(before, other_room + "\n" + after, room), (20, 19, Decimal(14)))

    def test_rejects_p95_reaching_15_ms(self):
        before = histogram("room", (1, 2, 2, 2))
        after = histogram("room", (2, 20, 22, 22))
        with self.assertRaisesRegex(ValueError, "P95.*15 ms"):
            canary_stats(before, after, "room")

        bounds = ("0", "14", "14.5", "15", "+Inf")
        before = histogram("room", (1, 2, 2, 2, 2), bounds)
        after = histogram("room", (2, 20, 21, 22, 22), bounds)
        with self.assertRaisesRegex(ValueError, "P95.*15 ms"):
            canary_stats(before, after, "room")

    def test_rejects_resets_and_inconsistent_histograms(self):
        before = histogram("room", (4, 6, 9, 10))
        for after in (histogram("room", (1, 2, 3, 4)), histogram("room", (7, 7, 10, 12))):
            with self.subTest(after=after), self.assertRaisesRegex(ValueError, "histogram counters"):
                canary_stats(before, after, "room")

    def test_accepts_cumulative_rates_covering_the_entire_recording(self):
        data = log(status(41_000, 7600), status(1_841_500, 345_000, low=-5000, high=5000), low=-5000, high=5000)
        self.assertEqual(resampling_stats(data, 41), (350_000, Decimal(-5000), Decimal(5000)))

    def test_rejects_a_final_summary_that_loses_an_earlier_extremum(self):
        data = log(status(41_000, 7600, low=-5000), status(1_841_500, 345_000))
        with self.assertRaisesRegex(ValueError, "cumulative"):
            resampling_stats(data, 41)

    def test_requires_ordered_cumulative_status_records_and_a_trailing_summary(self):
        first = status(41_000, 7600, low=-700)
        last = status(1_841_500, 345_000, low=-700)
        complete = log(first, last, low=-700)
        lines = complete.splitlines()
        with self.assertRaisesRegex(ValueError, "summary after the status"):
            resampling_stats("\n".join((lines[-1], *lines[:-1])), 41)

        reset = status(1_841_500, 7500, low=-700)
        contracted = status(1_841_500, 345_000, low=-600)
        for sample in (reset, contracted):
            with self.subTest(sample=sample), self.assertRaisesRegex(ValueError, "cumulative"):
                resampling_stats(log(first, sample, low=-700), 41)

    def test_checks_the_rate_limit_and_rendered_window(self):
        good_status = (status(41_000, 7600), status(1_841_500, 345_000))
        with self.assertRaisesRegex(ValueError, "exceeded 5000 ppm"):
            resampling_stats(log(*good_status, high=5001), 41)
        with self.assertRaisesRegex(ValueError, "rendered positions.*marker window"):
            resampling_stats(log(good_status[0], status(1_800_000, 345_000)), 41)


if __name__ == "__main__":
    unittest.main()
