"""Regression tests for the distributed capacity report."""

from contextlib import redirect_stdout
import csv
import io
from pathlib import Path
import tempfile
import unittest

from capacity_report import COLUMNS, measure


START = 1_000
ROOMS = 5
INTERVAL = 353


class CapacityReportTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def samples(self, first, last, *, total=None, shifted_ms=0, start_ns=START * 10**9):
        path = self.directory / f"worker-{first}.csv"
        with path.open("w", encoding="utf-8", newline="") as output:
            writer = csv.writer(output)
            columns = COLUMNS if total is None else [*COLUMNS, "total_rooms", "scheduled_unix_ns"]
            writer.writerow(columns)
            for room in range(first, last):
                for cycle in range(2):
                    row = ["127.0.0.1:7443", "a" * 64, start_ns, INTERVAL, 200, room, cycle, 1_000]
                    if total is not None:
                        offset = cycle * INTERVAL + room * INTERVAL // total + shifted_ms
                        row.extend([total, start_ns + offset * 10**6])
                    writer.writerow(row)
        return path

    def test_accepts_uneven_partitions_of_the_same_schedule(self):
        paths = [self.samples(0, 2, total=ROOMS), self.samples(2, ROOMS, total=ROOMS)]
        with redirect_stdout(io.StringIO()):
            self.assertTrue(measure(paths, 0, ROOMS, 200, 2, START, total_rooms=ROOMS))

    def test_rejects_a_worker_issuing_at_a_different_slot(self):
        paths = [self.samples(0, 2, total=ROOMS), self.samples(2, ROOMS, total=ROOMS, shifted_ms=1)]
        with self.assertRaisesRegex(ValueError, "scheduled issue time"):
            measure(paths, 0, ROOMS, 200, 2, START, total_rooms=ROOMS)

    def test_legacy_samples_cannot_verify_a_global_schedule(self):
        paths = [self.samples(0, 2), self.samples(2, ROOMS)]
        with redirect_stdout(io.StringIO()):
            self.assertTrue(measure(paths, 0, ROOMS, 200, 2, START))
        with self.assertRaisesRegex(ValueError, "missing global schedule"):
            measure(paths, 0, ROOMS, 200, 2, START, total_rooms=ROOMS)

    def test_rejects_a_different_room_plan(self):
        paths = [self.samples(0, 2, total=ROOMS), self.samples(2, ROOMS, total=ROOMS + 1)]
        with self.assertRaisesRegex(ValueError, "total room count"):
            measure(paths, 0, ROOMS, 200, 2, START, total_rooms=ROOMS)

    def test_rejects_room_counts_the_runner_cannot_schedule(self):
        paths = [self.samples(0, ROOMS, total=1 << 32)]
        with self.assertRaisesRegex(ValueError, "total room count"):
            measure(paths, 0, ROOMS, 200, 2, START)

    def test_global_start_must_be_a_whole_second(self):
        paths = [self.samples(0, ROOMS, total=ROOMS, start_ns=START * 10**9 + 1)]
        with self.assertRaisesRegex(ValueError, "invalid global schedule"):
            measure(paths, 0, ROOMS, 200, 2, None)


if __name__ == "__main__":
    unittest.main()
