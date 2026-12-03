#!/usr/bin/env python3
"""Regression checks for the recorded playback evidence used by M3."""

import array
from pathlib import Path
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import Mock

import m3_chaos
from m1_audio import SAMPLE_RATE, detect_markers, make_fixture, read_pcm


class CaptureEvidenceTests(unittest.TestCase):
    def test_waits_for_rendered_progress_before_triggering_a_fault(self):
        with TemporaryDirectory() as directory:
            log = Path(directory) / "player.log"
            log.write_text("position_ms=5010 rendered_ms=4999\nposition_ms=5020 rendered_ms=5000\n")
            process = Mock()
            process.poll.return_value = 0
            match = m3_chaos.wait_log(
                (process, log), r"\brendered_ms=(\d+)\b", time.monotonic() + 1,
                match_filter=lambda match: int(match[1]) >= 5000,
            )
        self.assertEqual(match[1], "5000")

    def test_detects_a_dropout_between_still_paired_markers(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "pilot.wav"
            make_fixture(path, 3, continuous=True)
            track, rate = read_pcm(path, 1)
        self.assertEqual(rate, SAMPLE_RATE)
        original = detect_markers(track, SAMPLE_RATE, 1800)
        self.assertEqual(list(original), [0, 1, 2])
        m3_chaos.verify_continuity(track, SAMPLE_RATE, 0)

        start = SAMPLE_RATE * 17 // 10
        frames = SAMPLE_RATE * 80 // 1000
        track[start:start + frames] = array.array("h", [0]) * frames
        self.assertEqual(detect_markers(track, SAMPLE_RATE, 1800), original)
        with self.assertRaisesRegex(AssertionError, "silent for 8[0-9]"):
            m3_chaos.verify_continuity(track, SAMPLE_RATE, 0)

    def test_recovery_uses_a_pair_after_the_event_cue(self):
        lanes = ({0: 100, 1: 1400}, {0: 105, 1: 1420})
        marker, elapsed, skew = m3_chaos.verify_event(
            "link_blackhole", 5.0, 500, lanes, 1000, [(1000, 5.5), (1800, 6.75)],
        )
        self.assertEqual((marker, elapsed, skew), (1, 1.75, 20.0))

    def test_recovery_rejects_a_pair_captured_after_the_deadline(self):
        lanes = ({1: 1400}, {1: 1420})
        with self.assertRaisesRegex(AssertionError, "within 10 s"):
            m3_chaos.verify_event(
                "server_restart", 5.0, 500, lanes, 1000, [(1400, 6.0), (1800, 15.01)],
            )

    def test_a_pair_straddling_the_event_or_at_50_ms_cannot_count(self):
        lanes = ({0: 475, 1: 1400}, {0: 505, 1: 1450})
        with self.assertRaisesRegex(AssertionError, "no aligned marker after"):
            m3_chaos.verify_event(
                "host_sigkill", 5.0, 500, lanes, 1000, [(2000, 6.0)],
            )

    def test_replay_requires_ordered_cues_and_progress_inside_the_recording(self):
        events = [(name, began) for name, began in zip(m3_chaos.EVENT_TONES, (1.0, 2.0, 3.0), strict=True)]
        cues = list(zip(m3_chaos.EVENT_TONES.values(), (100, 200, 300), strict=True))
        timing = {"events": events, "capture_progress": [(0, 0.0), (400, 4.0)]}
        m3_chaos.validate_timing(timing, cues, 400, 50, 350)

        with self.assertRaisesRegex(ValueError, "identify all three fault cues"):
            m3_chaos.validate_timing(timing, cues[::-1], 400, 50, 350)
        with self.assertRaisesRegex(ValueError, "verified playback interval"):
            m3_chaos.validate_timing(timing, cues, 400, 50, 300)
        with self.assertRaisesRegex(ValueError, "within the recording"):
            m3_chaos.validate_timing(timing, cues, 399, 50, 350)
        timing["events"] = [(name, 2.0) for name, _ in events]
        with self.assertRaisesRegex(ValueError, "strictly increasing"):
            m3_chaos.validate_timing(timing, cues, 400, 50, 350)

    def test_replay_rejects_a_cue_captured_before_its_fault(self):
        lanes = ({1: 1400}, {1: 1420})
        with self.assertRaisesRegex(ValueError, "cue does not match the fault time"):
            m3_chaos.verify_event(
                "server_restart", 5.0, 500, lanes, 1000, [(800, 4.9), (1800, 6.0)],
            )


if __name__ == "__main__":
    unittest.main()
