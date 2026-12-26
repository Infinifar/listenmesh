"""Check binary project inputs and runtime selection without requiring Xcode."""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import package

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import smoke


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


if __name__ == "__main__":
    unittest.main()
