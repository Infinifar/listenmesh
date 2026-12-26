"""Check binary project inputs and runtime selection without requiring Xcode."""

from pathlib import Path
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, call, patch

import package

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import smoke
import version_smoke as versions


class SourceTest(unittest.TestCase):
    def test_each_slice_receives_every_exported_swift_source(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            swift = root / "swift/ios"
            sources = swift / "Sources/ListenMesh"
            sources.mkdir(parents=True)
            for name in ("ListenMesh.swift", "ExtraAdapter.swift"):
                (sources / name).write_text(f"// {name}")
            for _, identifier in package.SLICES:
                native = swift / "ListenMeshFFI.xcframework" / identifier
                (native / "Headers").mkdir(parents=True)
                (native / "Headers/ListenMeshFFI.h").touch()
                (native / "liblmp_ffi.a").touch()
                project = root / identifier
                package.prepare_project(swift, project, identifier)
                self.assertEqual((project / "Sources/ExtraAdapter.swift").read_text(), "// ExtraAdapter.swift")
                self.assertTrue((project / "Sources/ListenMesh.swift").is_file())
            with patch.object(smoke, "run") as run:
                smoke.swift(root, root / "work")
            self.assertIn(sources / "ExtraAdapter.swift", run.call_args_list[0].args)


def runtime(version, available=True, device="iPhone-13"):
    return {
        "version": version,
        "identifier": f"com.apple.CoreSimulator.SimRuntime.iOS-{version.replace('.', '-')}",
        "isAvailable": available,
        "supportedDeviceTypes": [{"identifier": f"com.apple.CoreSimulator.SimDeviceType.{device}"}],
    }


class RuntimeTest(unittest.TestCase):
    def test_binary_adds_oldest_supported_iphone_runtime(self):
        runtimes = [runtime("13.7"), runtime("14.0"), runtime("17.3"), runtime("18.5"), runtime("26.1")]
        selected = smoke.simulator_targets(runtimes, "18.5", include_oldest=True)
        self.assertEqual([target[0] for target in selected], [runtimes[3]["identifier"], runtimes[1]["identifier"]])
        self.assertEqual(smoke.simulator_targets(runtimes, "18.5", include_oldest=False), selected[:1])

    def test_single_installed_runtime_is_used_once(self):
        runtimes = [runtime("14.0", available=False), runtime("16.2", device="iPad-Air"), runtime("18.5")]
        self.assertEqual(len(smoke.simulator_targets(runtimes, "18.5", include_oldest=True)), 1)

    def test_no_runtime_below_deployment_target(self):
        with self.assertRaises(OSError):
            smoke.simulator_targets([runtime("13.7")], "18.5", include_oldest=True)


class VersionTest(unittest.TestCase):
    def test_upgrade_and_rollback_preserve_each_pause(self):
        reports = [
            "version 0.1.3 step 0 0 401 420 480",
            "version 0.1.4 step 1 480 930 960 960",
            "version 0.1.3 step 2 960 1460 1580 1600",
        ]

        def exercise(sim, app, gateway, step, version, previous):
            return versions.validate(reports[step], version, step, previous)

        with (patch.object(versions, "build") as build, patch.object(versions, "exercise", side_effect=exercise)):
            versions.replacements("work", "repo", "app", "sim", "gateway", "0.1.4")
        self.assertEqual([item.args[-1] for item in build.call_args_list], ["0.1.3", "0.1.4", "0.1.3"])

    def test_wrong_version_step_position_or_progress_fails(self):
        for report in (
            "version 0.1.3 step 1 480 930 960 1000",
            "version 0x1x4 step 1 480 930 960 1000",
            "version 0.1.4 step 2 480 930 960 1000",
            "version 0.1.4 step 1 481 930 960 1000",
            "version 0.1.4 step 1 480 880 960 1000",
            "version 0.1.4 step 1 480 930 930 1000",
            "version 0.1.4 step 1 480 930 960 959",
            "version 0.1.4 step 1 480 930 960 1000 extra",
        ):
            with self.subTest(report=report), self.assertRaises(ValueError):
                versions.validate(report, "0.1.4", 1, 480)

    def test_termination_during_startup_cleans_server_simulator_and_directory(self):
        with (patch.object(smoke, "create_simulator", return_value="sim"),
              patch.object(smoke, "simctl") as simctl,
              patch.object(versions.subprocess, "Popen") as spawn,
              patch.object(versions.os, "killpg") as kill,
              patch.object(versions, "sleep", side_effect=lambda _: versions.terminate(signal.SIGTERM, None))):
            server = spawn.return_value.__enter__.return_value
            server.poll.side_effect = [None, None, 0]
            with self.assertRaises(SystemExit) as raised, TemporaryDirectory() as temp:
                with versions.simulator_session("test", "runtime", "phone"), versions.room_server(Path(temp), "lmp"):
                    self.fail("unexpected room startup")
        self.assertEqual(raised.exception.code, 128 + signal.SIGTERM)
        self.assertFalse(Path(temp).exists())
        self.assertTrue(spawn.call_args.kwargs["start_new_session"])
        kill.assert_called_once_with(server.pid, signal.SIGINT)
        server.wait.assert_called_once_with(timeout=20)
        self.assertEqual([item.args for item in simctl.call_args_list], [("shutdown", "sim"), ("delete", "sim")])

    def test_delete_after_simulator_shutdown_timeout(self):
        with (patch.object(smoke, "create_simulator", return_value="sim"),
              patch.object(smoke, "simctl", side_effect=[subprocess.TimeoutExpired("shutdown", 60), None]) as simctl):
            with self.assertRaises(subprocess.TimeoutExpired), versions.simulator_session("test", "runtime", "phone"):
                pass
        self.assertEqual(simctl.call_args, call("delete", "sim", timeout=60))

    def test_stuck_room_process_group_is_killed(self):
        server = Mock(pid=123)
        server.poll.return_value = None
        server.wait.side_effect = subprocess.TimeoutExpired("lmp", 20)
        with patch.object(versions.os, "killpg") as kill, self.assertRaises(subprocess.TimeoutExpired):
            versions.stop_server(server)
        self.assertEqual(kill.call_args_list, [call(123, signal.SIGINT), call(123, signal.SIGKILL)])


if __name__ == "__main__":
    unittest.main()
