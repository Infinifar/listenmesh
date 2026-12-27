#!/usr/bin/env python3
"""Check the numeric gates for a saved M2 acceptance run."""

from array import array
from contextlib import redirect_stdout
from io import StringIO
from decimal import Decimal
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import wave

import m2_check
from m1_audio import SAMPLE_RATE, make_fixture, read_pcm
from m2_check import canary_stats, resampling_stats
from replay_playback import M1_RANGES, check_m1, check_timing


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


class M2RecordingTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def capture(self, *, host_gap=False, guest_duplicate=False, seconds=6):
        fixture = self.directory / "fixture.wav"
        make_fixture(fixture, seconds, continuous=True)
        mono, rate = read_pcm(fixture, 1)
        lead = rate // 10
        host = array("h", [0]) * lead + mono
        guest = host[:]
        if host_gap:
            frame = lead + rate * 27 // 10 + rate // 800
            host[frame:frame + 256] = array("h", [0]) * 256
        if guest_duplicate:
            guest[lead + 2 * rate:lead + 3 * rate] = mono[rate:2 * rate]
        stereo = array("h", [0]) * (2 * len(host))
        stereo[::2], stereo[1::2] = host, guest
        if sys.byteorder != "little":
            stereo.byteswap()
        path = self.directory / "capture.wav"
        with wave.open(str(path), "wb") as wav:
            wav.setparams((2, 2, rate, 0, "NONE", ""))
            wav.writeframes(stereo.tobytes())
        return path

    def test_fixture_command_can_include_the_continuous_reference(self):
        path = self.directory / "fixture.wav"
        result = subprocess.run(
            [sys.executable, "-B", str(Path(__file__).with_name("m1_audio.py")),
             "make-fixture", str(path), "--seconds", "1", "--continuous"],
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        samples, rate = read_pcm(path, 1)
        self.assertEqual(rate, SAMPLE_RATE)
        self.assertGreater(max(samples[:rate // 4]), 128)

    def test_continuity_checks_only_the_selected_playback_window(self):
        m2_check.check_recording(self.capture(), range(1, 5), 1800, check_continuity=True)

    def test_duplicate_marker_reports_channel_and_both_recording_times(self):
        path = self.capture(guest_duplicate=True)
        with self.assertRaisesRegex(ValueError, r"right channel.*marker 1.*1\.35\d+ s.*2\.35\d+ s"):
            m2_check.check_recording(path, range(1, 5), 1800)

    def test_continuity_requires_the_full_recorded_interval(self):
        path = self.capture(seconds=5)
        with self.assertRaisesRegex(ValueError, "full continuity window"):
            m2_check.check_recording(path, range(1, 5), 1800, check_continuity=True)

    def test_continuity_rejects_the_observed_gap_with_perfect_marker_skew(self):
        path = self.capture(host_gap=True)
        m2_check.check_recording(path, range(1, 5), 1800)
        with self.assertRaisesRegex(ValueError, "host.*5\\.333 ms"):
            m2_check.check_recording(path, range(1, 5), 1800, check_continuity=True)


class PlaybackReplayTests(unittest.TestCase):
    def test_timing_counter_must_exist_once_with_callbacks_and_no_xruns(self):
        valid = "audio_timing playing_callbacks=12 output_xruns=0 realtime_denied=true"
        self.assertEqual(check_timing(valid), valid)
        for invalid in ("", valid + "\n" + valid, valid + " output_xruns=2",
                        valid.replace("12", "0"), valid.replace("xruns=0", "xruns=1")):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                check_timing(invalid)

    def test_m1_gates_use_each_channel_and_exclude_the_control_gaps(self):
        # Synthetic decoded onsets, one frame per millisecond.
        onsets = {marker: (marker + (6 if marker >= 22 else 0)) * 1000
                  for interval in M1_RANGES for marker in interval}
        samples = array("h", [700]) * (2 * (onsets[653] + 250))
        for frame in (onsets[21] + 500, onsets[54] + 500):
            samples[frame * 2:frame * 2 + 20] = array("h", [0]) * 20
        with redirect_stdout(StringIO()):
            check_m1(samples, 1000, onsets, onsets)
            with self.assertRaisesRegex(ValueError, "P95"):
                check_m1(samples, 1000, onsets, {key: value + 15 for key, value in onsets.items()})
            with self.assertRaisesRegex(ValueError, "maximum skew"):
                check_m1(samples, 1000, onsets, {**onsets, 6: onsets[6] + 50})
            bad_pause = {**onsets, 22: onsets[22] - 101}
            with self.assertRaisesRegex(ValueError, "pause"):
                check_m1(samples, 1000, bad_pause, bad_pause)
            start = 2 * (onsets[90] + 20) + 1
            samples[start:start + 10:2] = array("h", [0]) * 5
            with self.assertRaisesRegex(ValueError, "guest.*pilot gap"):
                check_m1(samples, 1000, onsets, onsets)


if __name__ == "__main__":
    unittest.main()
