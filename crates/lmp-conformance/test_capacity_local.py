"""Exercise the loopback capacity runner's preflight without opening sockets."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


RUNNER = Path(__file__).with_name("capacity_local.py")


class CapacityLocalTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.output = Path(directory.name) / "capacity"

    def run_capacity(self, *options):
        return subprocess.run(
            [sys.executable, "-B", RUNNER, "--output", self.output, *options],
            text=True, capture_output=True, timeout=20,
        )

    def test_dry_run_partitions_the_full_m4_schedule_without_launching(self):
        run = self.run_capacity("--dry-run", "--rooms", "5000", "--workers", "32")
        self.assertEqual(run.returncode, 0, run.stderr)
        plan = json.loads(run.stdout)
        self.assertEqual(plan["connections"], 1_000_000)
        self.assertEqual(plan["members"], 200)
        self.assertEqual((plan["rounds"], plan["round_ms"]), (3, 10_000))
        rooms = [room for worker in plan["workers"]
                 for room in range(worker["first_room"], worker["first_room"] + worker["rooms"])]
        self.assertEqual(rooms, list(range(5000)))
        self.assertFalse(self.output.exists())

    def test_dry_run_records_the_worker_receive_buffer(self):
        run = self.run_capacity("--dry-run", "--rooms", "5", "--worker-udp-recv-buffer", "4194304")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(json.loads(run.stdout)["worker_udp_recv_buffer"], 4194304)
        self.assertFalse(self.output.exists())

    def test_dry_run_records_explicit_worker_cpu_counts(self):
        run = self.run_capacity("--dry-run", "--rooms", "4", "--workers", "2", "--node-cpus", "2",
                                "--worker-cpu-counts", "4,1")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(json.loads(run.stdout)["cpu_counts"], {"node": 2, "workers": [4, 1]})
        self.assertFalse(self.output.exists())

    def test_rejects_invalid_worker_cpu_counts(self):
        for options, message in (
            (("--worker-cpu-counts", "1,1"), "requires --node-cpus"),
            (("--node-cpus", "1", "--worker-cpu-counts", "2"), "one count per worker"),
            (("--node-cpus", "1", "--worker-cpu-counts", "1,0"), "comma-separated positive CPU counts"),
        ):
            with self.subTest(options=options):
                run = self.run_capacity("--dry-run", "--rooms", "4", "--workers", "2", *options)
                self.assertEqual(run.returncode, 2)
                self.assertIn(message, run.stderr)
                self.assertFalse(self.output.exists())

    @unittest.skipUnless(hasattr(os, "sched_getaffinity"), "requires Linux CPU affinity")
    def test_live_plan_records_nonoverlapping_cpu_sets_in_worker_order(self):
        eligible = sorted(os.sched_getaffinity(0))
        if len(eligible) < 4:
            self.skipTest("requires four eligible CPUs")
        run = self.run_capacity("--rooms", "2", "--workers", "2", "--node-cpus", "1", "--worker-cpu-counts", "1,2",
                                "--node", "/bin/false", "--worker", "/bin/false")
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("could not initialize the node catalog", run.stderr)
        plan = json.loads((self.output / "plan.json").read_text(encoding="utf-8"))
        self.assertEqual(plan["cpu_affinity"], {"node": eligible[:1], "workers": [eligible[1:2], eligible[2:4]]})

    def test_dry_run_preserves_membership_across_mixed_room_groups(self):
        run = self.run_capacity(
            "--dry-run", "--room-group", "454:200:4", "--room-group", "108:3:1",
            "--room-group", "4438:2:2", "--max-connections", "100000",
        )
        self.assertEqual(run.returncode, 0, run.stderr)
        plan = json.loads(run.stdout)
        self.assertEqual((plan["rooms"], plan["connections"]), (5000, 100_000))
        self.assertEqual([(worker["first_room"], worker["rooms"], worker["members"])
                          for worker in plan["workers"]], [
            (0, 114, 200), (114, 114, 200), (228, 113, 200), (341, 113, 200),
            (454, 108, 3), (562, 2219, 2), (2781, 2219, 2),
        ])
        self.assertFalse(self.output.exists())

    def test_mixed_room_groups_share_the_connection_limit(self):
        run = self.run_capacity(
            "--room-group", "2:200:1", "--room-group", "3:2:1", "--max-connections", "405",
        )
        self.assertEqual(run.returncode, 2)
        self.assertIn("406 connections exceeds the connection limit", run.stderr)
        self.assertFalse(self.output.exists())

    def test_refuses_an_over_limit_run_before_creating_output(self):
        run = self.run_capacity("--rooms", "501", "--max-connections", "100000")
        self.assertEqual(run.returncode, 2)
        self.assertIn("exceeds the connection limit", run.stderr)
        self.assertFalse(self.output.exists())

    def test_failed_worker_stops_node_before_releasing_the_run(self):
        node = self.output.parent / "node"
        node.write_text(
            "#!/usr/bin/env python3\n"
            "import signal\n"
            "import sys\n"
            "if sys.argv[1] == 'rebalance':\n"
            "    sys.exit(0)\n"
            "signal.alarm(10)\n"
            "signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\n"
            "print(f'listening={sys.argv[2]} udp_recv_sockets=1', flush=True)\n"
            "signal.pause()\n",
            encoding="utf-8",
        )
        node.chmod(0o700)
        run = self.run_capacity("--node", node, "--worker", "/bin/false", "--rooms", "1", "--timeout", "5")
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("node_status=0", run.stdout)
        self.assertFalse((self.output / "release.json").exists())
        self.assertFalse((self.output / "report.txt").exists())
        pid = int((self.output / "node.pid").read_text(encoding="ascii"))
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)


if __name__ == "__main__":
    unittest.main()
