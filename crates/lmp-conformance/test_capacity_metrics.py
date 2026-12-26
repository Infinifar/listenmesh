"""Exercise the Linux resource sampler using small files and a mock coordinator."""

import csv
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import capacity_metrics as metrics


class SummaryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.output = Path(temp.name) / "sample.v1"
        self.output.mkdir()
        self.plan = dict(rooms=2, connections=6, transport="mixed", wss_connections=3, quic_connections=3,
                         rounds=2, round_ms=2000, workers=[
                             dict(first_room=0, rooms=1, members=2),
                             dict(first_room=1, rooms=1, members=4),
                         ])
        self.release = dict(run_id=17, start_monotonic_ns=10 * metrics.SECOND, connected=6,
                            wss_connected=3, quic_connected=3, transport="mixed")
        (self.output / "plan.json").write_text(json.dumps(self.plan))
        (self.output / "release.json").write_text(json.dumps(self.release))
        (self.output / "report.txt").write_text(
            "transport=mixed connected=6 wss_connected=3 quic_connected=3 rooms=2 intents=4 "
            "receipts=12 p99_ms=2.010 p99_below_50_ms=true\n"
            "members_per_room=4 rooms=1 intents=2 p99_ms=2.010\n")
        for index in (1, 2):
            fields = (f"run_id=17 rooms=1 members_per_room={index * 2} connected={index * 2} "
                      f"admission_retries={index} transport=mixed wss_connected={index}")
            (self.output / f"worker-{index}.log").write_text(f"ready {fields}\nloaded {fields}\n")
        self.rows = [
            dict(mono_ns=int(stamp * metrics.SECOND), node_cpu_s=cpu, worker_cpu_s=cpu*2,
                 node_rss=node, worker_rss=worker, udp_node_drops=i, udp_worker_drops=2*i,
                 udp_q_peak=q, **{field: 3*i for field in metrics.TCP})
            for i, (stamp, cpu, node, worker, q) in enumerate([
                (9, 1, 999, 999, 999), (10.25, 2, 100, 10, 1), (12, 4, 20, 90, 8),
                (13.75, 9, 40, 60, 2), (15, 0, 0, 0, 999),
            ])
        ]

    def summary(self):
        with metrics.metrics_file(self.output).open("w", newline="") as stream:
            writer = csv.DictWriter(stream, fieldnames=self.rows[0].keys())
            writer.writeheader()
            writer.writerows(self.rows)
        return metrics.summarize(self.output)

    def test_legacy_samples_exclude_admission_and_shutdown(self):
        result = self.summary()
        self.assertEqual(result["samples"], 3)
        self.assertEqual(result["sampled_s"], 3.5)
        self.assertEqual(result["admission_retries"], 3)
        self.assertEqual(result["node"], dict(mean_cpu_cores=2, peak_rss_bytes=100, udp_socket_drops=2))
        self.assertEqual(result["worker"], dict(mean_cpu_cores=4, peak_rss_bytes=90, udp_socket_drops=4))
        self.assertEqual(result["peak_combined_rss_bytes"], 110)
        self.assertEqual(result["peak_node_udp_rx_queue_bytes"], 8)
        self.assertEqual(result["tcp_network_namespace_delta"]["RetransSegs"], 6)
        self.assertEqual(result["udp_scope"], "legacy_loopback_address_filter")

    def test_matching_release_required(self):
        for row in self.rows:
            row["run_id"] = 17
        self.assertEqual(self.summary()["udp_scope"], "participant_socket_inodes")
        self.rows[2]["run_id"] = 18
        with self.assertRaisesRegex(ValueError, "mismatched"):
            self.summary()

    def test_reject_invalid_samples(self):
        for field, invalid in (("mono_ns", 1), ("node_cpu_s", "nan"), ("worker_cpu_s", -1),
                               ("worker_rss", 0), ("udp_node_drops", 0), ("ListenDrops", 0)):
            with self.subTest(field=field), patch.dict(self.rows[2], {field: invalid}):
                with self.assertRaises(ValueError):
                    self.summary()

    def test_reject_short_window(self):
        self.rows = self.rows[:2]
        with self.assertRaisesRegex(ValueError, "two samples"):
            self.summary()

    def test_reject_duplicate_readiness(self):
        log = self.output / "worker-1.log"
        log.write_text(log.read_text() * 2)
        with self.assertRaisesRegex(ValueError, "readiness"):
            self.summary()

    def test_reject_incomplete_report(self):
        report = self.output / "report.txt"
        report.write_text(report.read_text().replace("receipts=12", "receipts=11"))
        with self.assertRaisesRegex(ValueError, "capacity report"):
            self.summary()


class CollectorTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name)
        self.net = self.path / "net"
        self.net.mkdir()

    def test_own_process_only(self):
        (self.path / "stat").write_text("2 (name ) with spaces) S 88 " + "0 " * 9 +
                                        "123 45 " + "0 " * 6 + "991 0 93")
        self.assertEqual(metrics.process_stats(self.path, 88), (991, 168, 93))
        with self.assertRaisesRegex(ValueError, "coordinator"):
            metrics.process_stats(self.path, 42)

    def test_socket_scope_and_node_queue_peak(self):
        (self.net / "udp").write_text("header\n" + "".join(
            f"1: 0100007F:1111 00000000:0000 07 0:{queue:x} 0:0 0 1 0 {inode} 2 0 {drops}\n"
            for inode, queue, drops in ((10, 100, 3), (11, 80, 2), (12, 500, 4), (15, 900, 49))))
        result, found = metrics.udp_counters(self.path, {10: "node", 11: "node", 12: "worker"})
        self.assertEqual(found, {10, 11, 12})
        self.assertEqual(result, dict(udp_node_drops=5, udp_worker_drops=4, udp_q_peak=100))

    def test_system_counters_use_named_fields(self):
        (self.net / "snmp").write_text("Tcp: InSegs RetransSegs\nTcp: 88 5\n")
        (self.net / "netstat").write_text(
            "TcpExt: ListenDrops TCPRcvQDrop ListenOverflows TCPBacklogDrop\nTcpExt: 1 4 2 3\n")
        self.assertEqual(metrics.tcp_counters(self.path), dict(zip(metrics.TCP, [5, 1, 2, 3, 4])))

    def test_observe_owned_processes_only_between_start_and_end(self):
        worker_count = dict(workers=[{}], transport="mixed", sources_per_worker=1, rounds=2, round_ms=1000)
        release = dict(run_id=12, start_monotonic_ns=metrics.SECOND)
        (self.path / "plan.json").write_text(json.dumps(worker_count))
        (self.path / "release.json").write_text(json.dumps(release))
        fake = Mock(pid=50)
        fake.poll.return_value = None
        fake.wait.side_effect = subprocess.TimeoutExpired("test", 1)
        participants = ([("node", self.path / "node", 134), ("worker", self.path / "worker", 134)],
                        {101: "node", 102: "worker"})
        stamp = iter([0, metrics.SECOND, metrics.SECOND, 2 * metrics.SECOND, 2 * metrics.SECOND, 3 * metrics.SECOND])
        writer = Mock()
        with (patch.object(metrics, "participants", return_value=participants),
              patch.object(metrics, "udp_counters", return_value=({}, {101, 102})),
              patch.object(metrics, "tcp_counters", return_value={}),
              patch.object(metrics, "process_stats", return_value=(134, 30, 5)),
              patch.object(metrics.time, "monotonic_ns", side_effect=stamp)):
            metrics.monitor(fake, self.path, writer, 1000)
        rows = [call.args[0] for call in writer.writerow.call_args_list]
        self.assertEqual([row["mono_ns"] for row in rows], [n * metrics.SECOND for n in (1, 2, 3)])
        self.assertEqual(rows[0]["run_id"], 12)
        self.assertEqual(rows[0]["worker_rss"], 5 * metrics.os.sysconf("SC_PAGE_SIZE"))

    def test_duplicate_pid_rejected(self):
        (self.path / "node.pid").write_text("1")
        (self.path / "worker-1.pid").write_text("1")
        (self.path / "1/fd").mkdir(parents=True)
        plan = dict(workers=[{}], transport="wss")
        with patch.object(metrics, "process_stats", return_value=(1, 0, 2)):
            with self.assertRaisesRegex(ValueError, "duplicate"):
                metrics.participants(self.path, plan, 4, self.path)

    @patch.object(metrics, "RUNNER", Path(__file__))
    @patch("capacity_metrics.subprocess.Popen")
    @patch("capacity_metrics.monitor", side_effect=ValueError("counter"))
    def test_cleanup_on_sample_error(self, monitor, spawn):
        process = spawn.return_value.__enter__.return_value
        process.poll.return_value = None
        process.wait.side_effect = subprocess.TimeoutExpired("coordinator", 60)
        output = self.path / "run"
        with patch("capacity_metrics.os.killpg") as kill, self.assertRaisesRegex(ValueError, "counter"):
            metrics.collect(output, ["--rooms", "1"], 200)
        process.terminate.assert_called_once()
        kill.assert_called_once_with(process.pid, metrics.signal.SIGKILL)
        self.assertTrue(spawn.call_args.kwargs["start_new_session"])
        with self.assertRaises(FileExistsError):
            metrics.collect(output, ["--rooms", "1"], 200)
        spawn.assert_called_once()

    def test_never_launch_against_existing_output(self):
        with patch("capacity_metrics.subprocess.Popen") as spawn:
            with self.assertRaises(ValueError):
                metrics.collect(self.path, ["--rooms", "1"], 200)
            with self.assertRaises(ValueError):
                metrics.collect(self.path / "run", ["--output", "other"], 200)
            spawn.assert_not_called()


if __name__ == "__main__":
    unittest.main()
