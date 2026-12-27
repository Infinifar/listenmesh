"""Exercise capacity preflight and process supervision with local fixtures."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from textwrap import dedent
import unittest
from unittest.mock import patch


from capacity_local import check_socket_limit, wss_address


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

    def executable(self, name, source):
        path = self.output.parent / name
        path.write_text(f"#!{sys.executable}\n" + source, encoding="utf-8")
        path.chmod(0o700)
        return path

    def node(self, after_listening="signal.pause()\n"):
        return self.executable("node", dedent("""\
            from pathlib import Path
            import signal
            import sys
            import time

            if sys.argv[1] == 'rebalance':
                sys.exit(0)
            signal.alarm(12)
            signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
            output = Path(sys.argv[3]).parent
            wss = ""
            if "--wss-bind" in sys.argv:
                options = dict(zip(sys.argv[7::2], sys.argv[8::2], strict=True))
                assert options["--wss-bind"] == "127.0.0.1:0"
                assert options["--wss-origin"] == "https://player.example"
                assert Path(options["--wss-cert"]).is_file() and Path(options["--wss-key"]).is_file()
                wss = " wss=127.0.0.1:9443"
            print(f'listening={sys.argv[2]} udp_recv_sockets=1{wss}', flush=True)
            """) + after_listening)

    def worker(self, after_start, before_ready=""):
        setup = dedent("""\
            import csv
            from pathlib import Path
            import signal
            import sys
            import time

            signal.alarm(12)
            rooms, members = map(int, sys.argv[6:8])
            options = dict(zip(sys.argv[8::2], sys.argv[9::2], strict=True))
            samples = Path(options['--samples'])
            first_room = int(options['--first-room'])
            run_id = options['--wait-for-start']
            """)
        ready = dedent("""\
            web = ""
            if mode := options.get("--transport"):
                count = rooms * members // 2 if mode == "mixed" else rooms * members
                web = f" transport={mode} wss_connected={count}"
            print(f'ready rooms={rooms} members_per_room={members} '
                  f'connected={rooms * members} run_id={run_id}{web}', flush=True)
            start = int(sys.stdin.readline()) * 1_000_000_000
            samples.with_suffix('.started').touch()
            """)
        return self.executable("worker", setup + before_ready + ready + after_start)

    def assert_children_reaped(self, names):
        for name in names:
            path = self.output / f"{name}.pid"
            pid = int(path.read_text(encoding="ascii"))
            with self.subTest(process=name), self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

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

    @unittest.skipUnless(os.name == "posix", "POSIX descriptor limits")
    def test_socket_limit_accounts_for_node_and_mixed_worker(self):
        import resource
        plan = dict(transport="mixed", workers=[dict(rooms=500, members=200)],
                    wss_connections=50_000, sources_per_worker=64, udp_recv_sockets=8)
        for limit in (1024, 50_009, 50_050, 50_064):
            with self.subTest(limit=limit), patch("resource.getrlimit", return_value=(limit, 131072)):
                with self.assertRaisesRegex(ValueError, "50009 node sockets.*50064 sockets per worker"):
                    check_socket_limit(plan)
        with patch("resource.getrlimit", return_value=(65536, 65536)):
            check_socket_limit(plan)
            plan.update(transport="wss", wss_connections=100_000)
            with self.assertRaisesRegex(ValueError, "100009 node sockets"):
                check_socket_limit(plan)
        for high in (131072, resource.RLIM_INFINITY):
            with patch("resource.getrlimit", return_value=(high, high)):
                check_socket_limit(plan)
        check_socket_limit({"wss_connections": 0})

    @unittest.skipUnless(os.name == "posix", "POSIX descriptor limits")
    def test_low_limit_fails_before_creating_any_files_but_allows_dry_run(self):
        # Lower only the child coordinator's soft limit.
        code = """
import resource, runpy, sys
_, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
resource.setrlimit(resource.RLIMIT_NOFILE, (min(256, hard) if hard != resource.RLIM_INFINITY else 256, hard))
sys.path.insert(0, sys.argv[1])
sys.argv = sys.argv[2:]
runpy.run_path(sys.argv[0], run_name='__main__')
"""
        command = [sys.executable, "-B", "-c", code, RUNNER.parent, RUNNER,
                   "--output", self.output, "--transport", "wss", "--rooms", "5",
                   "--node", "/bin/false", "--worker", "/bin/false"]
        for dry in (True, False):
            run = subprocess.run([*command, *(["--dry-run"] if dry else [])],
                                 capture_output=True, text=True, timeout=10)
            self.assertEqual(run.returncode, 0 if dry else 2, run.stderr)
            if not dry:
                self.assertIn("RLIMIT_NOFILE", run.stderr)
            self.assertFalse(self.output.exists())

    def test_wss_listener_must_be_loopback_with_a_concrete_port(self):
        self.assertEqual(wss_address("listening=127.0.0.1:7443 wss=127.0.0.1:9443,127.0.0.1:9444"),
                         "127.0.0.1:9443")
        for line in ("", "wss=127.0.0.1:0", "wss=127.0.0.1:9443,192.0.2.1:9444", "wss=127.0.0.1:65536"):
            with self.subTest(line=line), self.assertRaises(ValueError):
                wss_address(line)

    def test_transport_counts_and_live_cap_apply_to_the_whole_plan(self):
        for mode, web in (("quic", 0), ("mixed", 50_000), ("wss", 100_000)):
            with self.subTest(mode=mode):
                groups = ("--room-group", "400:200:4", "--room-group", "200:100:3", "--transport", mode)
                dry = self.run_capacity("--dry-run", *groups)
                self.assertEqual(dry.returncode, 0, dry.stderr)
                plan = json.loads(dry.stdout)
                self.assertEqual((plan["wss_connections"], plan["quic_connections"]), (web, 100_000 - web))
                live = self.run_capacity(*groups, "--room-group", "1:2:1", "--max-connections", "100002",
                                         "--node", "/bin/false", "--worker", "/bin/false")
                self.assertEqual(live.returncode, 2, live.stderr)
                self.assertIn("limit of 100000", live.stderr)
        odd = self.run_capacity("--dry-run", "--transport", "mixed", "--room-group", "2:3:1")
        self.assertEqual(odd.returncode, 2)
        self.assertIn("even number", odd.stderr)
        self.assertFalse(self.output.exists())

    @unittest.skipUnless(shutil.which("openssl"), "OpenSSL required to create a private test identity")
    def test_mixed_run_correlates_mock_node_and_worker_with_private_test_identity(self):
        self.check_web_run("mixed", 4)

    @unittest.skipUnless(shutil.which("openssl"), "OpenSSL required to create a private test identity")
    def test_wss_run_has_no_quic_connections(self):
        self.check_web_run("wss", 8)

    def check_web_run(self, transport, expected):
        worker = self.worker(dedent("""\
            import hashlib
            mode = options["--transport"]
            web = members // 2 if mode == "mixed" else members
            assert options["--wss-address"] == "127.0.0.1:9443"
            assert sys.argv.count("--source-ip") == 4
            pin = hashlib.sha256(Path(options["--wss-cert-der"]).read_bytes()).hexdigest()
            with samples.open("w", encoding="utf-8", newline="") as output:
                writer = csv.writer(output)
                writer.writerow(("node", "certificate_sha256", "start_unix_ns", "round_ms", "members",
                                 "room", "round", "latency_ns", "total_rooms", "scheduled_unix_ns", "run_id",
                                 "transport", "wss_node", "wss_certificate_sha256", "wss_members"))
                writer.writerow((sys.argv[2], "ab" * 32, start, options["--round-ms"], members, 0, 0,
                                 1000, 1, start, run_id, mode, options["--wss-address"], pin, web))
            """))
        run = self.run_capacity("--node", self.node(), "--worker", worker, "--rooms", "1", "--members", "8",
                                "--rounds", "1", "--sources", "4", "--transport", transport, "--timeout", "5")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn(f"transport={transport} wss_connected={expected} quic_connected={8 - expected}", run.stdout)
        self.assertEqual((self.output / "wss-key.pem").stat().st_mode & 0o777, 0o600)
        self.assertEqual((self.output / "join.token").stat().st_size, 32)
        self.assert_children_reaped(("node", "worker-1"))

    def test_dry_run_records_udp_receive_settings(self):
        run = self.run_capacity("--dry-run", "--rooms", "5", "--worker-udp-recv-buffer", "4194304",
                                "--udp-recv-sockets", "8", "--udp-recv-buffer", "123456")
        self.assertEqual(run.returncode, 0, run.stderr)
        plan = json.loads(run.stdout)
        self.assertEqual(plan["worker_udp_recv_buffer"], 4194304)
        self.assertEqual(plan["udp_recv_sockets"], 8)
        self.assertEqual(plan["udp_recv_buffer"], 123456)
        self.assertFalse(self.output.exists())

    def test_dry_run_records_explicit_worker_cpu_counts(self):
        run = self.run_capacity("--dry-run", "--rooms", "4", "--workers", "2", "--node-cpus", "2",
                                "--worker-cpu-counts", "4,1")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(json.loads(run.stdout)["cpu_counts"], {"node": 2, "workers": [4, 1]})
        self.assertFalse(self.output.exists())

    def test_dry_run_records_how_many_workers_admit_together(self):
        for options, expected in (((), 4), (("--stagger",), 1), (("--parallel-workers", "2"), 2)):
            with self.subTest(options=options):
                run = self.run_capacity("--dry-run", "--rooms", "4", "--workers", "4", *options)
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertEqual(json.loads(run.stdout).get("parallel_workers"), expected)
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
        run = self.run_capacity("--node", self.node(), "--worker", "/bin/false", "--rooms", "1", "--timeout", "5")
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("node_status=0", run.stdout)
        self.assertFalse((self.output / "release.json").exists())
        self.assertFalse((self.output / "report.txt").exists())
        self.assert_children_reaped(("node", "worker-1"))

    def test_admission_waits_for_each_group_before_starting_the_next(self):
        before_ready = dedent("""\
            group_start = first_room // 2 * 2
            if not all((samples.parent / f'ready-{i}').is_file() for i in range(group_start)):
                sys.exit(24)
            (samples.parent / f'launched-{first_room}').touch()
            if first_room < 4:
                partner = first_room ^ 1
                while not (samples.parent / f'launched-{partner}').is_file():
                    time.sleep(0.01)
                time.sleep(0.15)
            (samples.parent / f'ready-{first_room}').touch()
            """)
        worker = self.worker("if first_room == 4:\n    sys.exit(29)\nsignal.pause()\n", before_ready)
        run = self.run_capacity("--node", self.node(), "--worker", worker, "--rooms", "5", "--members", "2",
                                "--workers", "5", "--parallel-workers", "2", "--timeout", "5")
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("generator exited with code 29", run.stderr)
        release = json.loads((self.output / "release.json").read_text(encoding="ascii"))
        self.assertEqual(release["connected"], 10)
        self.assert_children_reaped(("node", *(f"worker-{i}" for i in range(1, 6))))

    def test_failed_worker_reaps_other_processes_after_releasing_the_run(self):
        worker = self.worker(dedent("""\
            if first_room == 0:
                while not (samples.parent / 'worker-2.started').is_file():
                    time.sleep(0.01)
                sys.exit(23)
            signal.pause()
            """))
        run = self.run_capacity("--node", self.node(), "--worker", worker, "--rooms", "2", "--members", "2",
                                "--workers", "2", "--timeout", "4")
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("generator exited with code 23", run.stderr)
        self.assertIn("worker-1.log", run.stderr)
        self.assertTrue((self.output / "release.json").is_file())
        self.assertFalse((self.output / "report.txt").exists())
        self.assert_children_reaped(("node", "worker-1", "worker-2"))

    def test_node_exit_reaps_worker_even_when_node_returns_success(self):
        node = self.node(dedent("""\
            while not (output / 'worker-1.started').is_file():
                time.sleep(0.01)
            sys.exit(0)
            """))
        run = self.run_capacity("--node", node, "--worker", self.worker("signal.pause()\n"),
                                "--rooms", "1", "--members", "2", "--timeout", "4")
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("node exited during measurement with code 0", run.stderr)
        self.assertIn("node.log", run.stderr)
        self.assertTrue((self.output / "release.json").is_file())
        self.assertFalse((self.output / "report.txt").exists())
        self.assert_children_reaped(("node", "worker-1"))

    def test_pools_complete_samples_from_a_worker_with_a_failing_local_p99(self):
        worker = self.worker(dedent("""\
            interval, total = int(options['--round-ms']), int(options['--total-rooms'])
            with samples.open('w', encoding='utf-8', newline='') as output:
                writer = csv.writer(output)
                writer.writerow(('node', 'certificate_sha256', 'start_unix_ns', 'round_ms', 'members',
                                 'room', 'round', 'latency_ns', 'total_rooms', 'scheduled_unix_ns', 'run_id'))
                for room in range(first_room, first_room + rooms):
                    scheduled = start + room * interval // total * 1_000_000
                    latency = 51_000_000 if room == 0 else 1_000_000
                    writer.writerow((sys.argv[2], 'ab' * 32, start, interval, members, room, 0,
                                     latency, total, scheduled, run_id))
            if first_room == 0:
                print('Error: "measured P99 is at least 50 ms"', file=sys.stderr)
                sys.exit(1)
            """))
        run = self.run_capacity("--node", self.node(), "--worker", worker, "--rooms", "100", "--members", "2",
                                "--workers", "2", "--rounds", "1", "--timeout", "4")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("worker_statuses=[1, 0]", run.stdout)
        report = (self.output / "report.txt").read_text(encoding="ascii")
        self.assertIn("p99_ms=1.000 max_ms=51.000 p99_below_50_ms=true", report)
        self.assert_children_reaped(("node", "worker-1", "worker-2"))


if __name__ == "__main__":
    unittest.main()
