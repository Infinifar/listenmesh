"""Regression tests for the distributed capacity report."""

from contextlib import redirect_stdout
import csv
import io
from pathlib import Path
import tempfile
import unittest

from capacity_report import COLUMNS, WSS_COLUMNS, measure


START = 1_000
ROOMS = 5
INTERVAL = 353


class CapacityReportTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def samples(self, first, last, *, total=None, shifted_ms=0, start_ns=START * 10**9, run_id=None,
                members=200, web=()):
        path = self.directory / f"worker-{first}.csv"
        with path.open("w", encoding="utf-8", newline="") as output:
            writer = csv.writer(output)
            columns = COLUMNS if total is None else [*COLUMNS, "total_rooms", "scheduled_unix_ns"]
            if run_id is not None:
                columns = [*columns, "run_id"]
            writer.writerow([*columns, *WSS_COLUMNS] if web else columns)
            for room in range(first, last):
                for cycle in range(2):
                    row = ["127.0.0.1:7443", "a" * 64, start_ns, INTERVAL, members, room, cycle, 1_000]
                    if total is not None:
                        offset = cycle * INTERVAL + room * INTERVAL // total + shifted_ms
                        row.extend([total, start_ns + offset * 10**6])
                    if run_id is not None:
                        row.append(run_id)
                    writer.writerow([*row, *web])
        return path

    def test_web_reports_bind_mode_listener_certificate_and_counts(self):
        endpoint = ("127.0.0.1:9443", "b" * 64)
        for mode, web in (("wss", 200), ("mixed", 100)):
            path = self.samples(0, ROOMS, total=ROOMS, run_id=9, web=(mode, *endpoint, web))
            with redirect_stdout(io.StringIO()) as report:
                self.assertTrue(measure([path], 0, ROOMS, 200, 2, START,
                                        total_rooms=ROOMS, run_id=9, transport=mode, expected_wss=endpoint))
            self.assertIn(f"transport={mode} wss_connected={web * ROOMS} quic_connected={(200-web) * ROOMS}",
                          report.getvalue())
            self.assertIn("receipts=2000", report.getvalue())
            with self.assertRaisesRegex(ValueError, "transport"):
                measure([path], 0, ROOMS, 200, 2, START, transport="quic")
            with self.assertRaisesRegex(ValueError, "WSS node or pin"):
                measure([path], 0, ROOMS, 200, 2, START, expected_wss=(endpoint[0], "c" * 64))

    def test_rejects_invalid_web_membership_and_endpoint(self):
        for mode, count, endpoint in (("wss", 100, "127.0.0.1:9443"), ("mixed", 99, "127.0.0.1:9443"),
                                      ("wss", 200, "192.0.2.1:9443"), ("mixed", 100, "127.0.0.1:0")):
            with self.subTest(mode=mode, count=count, endpoint=endpoint), self.assertRaises(ValueError):
                path = self.samples(0, ROOMS, web=(mode, endpoint, "b" * 64, count))
                measure([path], 0, ROOMS, 200, 2, START)

    def test_does_not_pool_different_web_runs_or_legacy_quic(self):
        host = "127.0.0.1:9443"
        first = self.samples(0, 2, web=("mixed", host, "b" * 64, 100))
        for other in ((), ("mixed", host, "c" * 64, 100), ("wss", host, "b" * 64, 200)):
            with self.assertRaisesRegex(ValueError, "transport"):
                measure([first, self.samples(2, ROOMS, web=other)], 0, ROOMS, 200, 2, START)

    def test_accepts_uneven_partitions_of_the_same_schedule(self):
        paths = [self.samples(0, 2, total=ROOMS), self.samples(2, ROOMS, total=ROOMS)]
        with redirect_stdout(io.StringIO()):
            self.assertTrue(measure(paths, 0, ROOMS, 200, 2, START, total_rooms=ROOMS))

    def test_reports_mixed_membership_and_checks_each_planned_room_size(self):
        full = self.samples(0, 2, total=ROOMS)
        small = self.samples(2, ROOMS, total=ROOMS, members=2)
        membership = {0: 200, 1: 200, 2: 2, 3: 2, 4: 2}
        with redirect_stdout(io.StringIO()) as report:
            self.assertTrue(measure([full, small], 0, ROOMS, 2, 2, START, total_rooms=ROOMS,
                                    expected_members=membership))
        self.assertIn("connected=406", report.getvalue())
        self.assertIn("members_per_room=200 rooms=2 intents=4 p99_ms=0.001", report.getvalue())
        self.assertIn("members_per_room=2 rooms=3 intents=6 p99_ms=0.001", report.getvalue())

        wrong_size = self.samples(0, 2, total=ROOMS, members=201)
        with self.assertRaisesRegex(ValueError, "planned membership"):
            measure([wrong_size, small], 0, ROOMS, 2, 2, START, total_rooms=ROOMS,
                    expected_members=membership)

    def test_pools_only_samples_from_the_same_coordinated_run(self):
        first = self.samples(0, 2, total=ROOMS, run_id=713)
        second = self.samples(2, ROOMS, total=ROOMS, run_id=713)
        with redirect_stdout(io.StringIO()):
            self.assertTrue(measure([first, second], 0, ROOMS, 200, 2, START, total_rooms=ROOMS))
        different = self.samples(2, ROOMS, total=ROOMS, run_id=714)
        with self.assertRaisesRegex(ValueError, "run"):
            measure([first, different], 0, ROOMS, 200, 2, START, total_rooms=ROOMS)

    def test_rejects_a_worker_issuing_at_a_different_slot(self):
        paths = [self.samples(0, 2, total=ROOMS), self.samples(2, ROOMS, total=ROOMS, shifted_ms=1)]
        with self.assertRaisesRegex(ValueError, "scheduled issue time"):
            measure(paths, 0, ROOMS, 200, 2, START, total_rooms=ROOMS)

    def test_requires_the_requested_round_interval(self):
        path = self.samples(0, ROOMS, total=ROOMS)
        with redirect_stdout(io.StringIO()):
            self.assertTrue(measure([path], 0, ROOMS, 200, 2, START, round_ms=INTERVAL))
        with self.assertRaisesRegex(ValueError, "round interval"):
            measure([path], 0, ROOMS, 200, 2, START, round_ms=INTERVAL * 2)

    def test_requires_the_requested_coordinated_run(self):
        path = self.samples(0, ROOMS, total=ROOMS, run_id=713)
        with redirect_stdout(io.StringIO()):
            self.assertTrue(measure([path], 0, ROOMS, 200, 2, START, run_id=713))
        with self.assertRaisesRegex(ValueError, "requested run ID"):
            measure([path], 0, ROOMS, 200, 2, START, run_id=714)
        path = self.samples(0, ROOMS, total=ROOMS)
        with self.assertRaisesRegex(ValueError, "requested run ID"):
            measure([path], 0, ROOMS, 200, 2, START, run_id=713)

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
