"""Check the CLI archives produced for GitLab release candidates."""

from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest
from zipfile import ZipFile


ROOT = Path(__file__).resolve().parents[1]
REVISION = "ab" * 20
LINUX = "x86_64-unknown-linux-gnu"
WINDOWS = "x86_64-pc-windows-msvc"


class PackageCliTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.binaries = self.root / "binaries"
        self.binaries.mkdir()
        self.output = self.root / "output"

    def package(self, target, output=None):
        return subprocess.run(
            [sys.executable, "-B", ROOT / "tools/package_cli.py", self.binaries,
             output or self.output, target, REVISION],
            capture_output=True, text=True,
        )

    def assert_manifest(self, manifest, target, files):
        self.assertEqual(manifest, {
            "revision": REVISION,
            "target": target,
            "files": {name: sha256(data).hexdigest() for name, data in files.items()},
        })

    def assert_checksum(self, archive):
        sidecar = archive.with_name(archive.name + ".sha256")
        self.assertEqual(sidecar.read_text(), f"{sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")

    def test_linux_archive_preserves_executable_modes_and_is_reproducible(self):
        (self.binaries / "lmp").write_bytes(b"server and client")
        (self.binaries / "lmp-conformance").write_bytes(b"Unix scenario runner")
        second = self.root / "second"
        for output in (self.output, second):
            result = self.package(LINUX, output)
            self.assertEqual(result.returncode, 0, result.stderr)

        prefix = f"listenmesh-cli-{REVISION[:12]}-x86_64-linux-gnu"
        archive = self.output / f"{prefix}.tar.gz"
        self.assertEqual(archive.read_bytes(), (second / archive.name).read_bytes())
        with tarfile.open(archive, "r:gz") as bundle:
            files = {}
            for name in ("lmp", "lmp-conformance", "LICENSE-APACHE", "LICENSE-MIT"):
                entry = bundle.getmember(f"{prefix}/{name}")
                self.assertEqual(entry.mode, 0o755 if name.startswith("lmp") else 0o644)
                files[name] = bundle.extractfile(entry).read()
            self.assertEqual(files["lmp"], b"server and client")
            self.assertEqual(files["lmp-conformance"], b"Unix scenario runner")
            self.assert_manifest(json.load(bundle.extractfile(f"{prefix}/manifest.json")), LINUX, files)
        self.assert_checksum(archive)

    def test_windows_archive_contains_the_cli_and_licenses(self):
        (self.binaries / "lmp.exe").write_bytes(b"Windows CLI")
        (self.binaries / "lmp-conformance.exe").write_bytes(b"Unsupported scenario launcher")
        result = self.package(WINDOWS)
        self.assertEqual(result.returncode, 0, result.stderr)

        prefix = f"listenmesh-cli-{REVISION[:12]}-x86_64-windows-msvc"
        archive = self.output / f"{prefix}.zip"
        with ZipFile(archive) as bundle:
            files = {name: bundle.read(f"{prefix}/{name}") for name in ("lmp.exe", "LICENSE-APACHE", "LICENSE-MIT")}
            self.assertEqual(files["lmp.exe"], b"Windows CLI")
            self.assertEqual(set(bundle.namelist()), {f"{prefix}/{name}" for name in (*files, "manifest.json")})
            self.assert_manifest(json.loads(bundle.read(f"{prefix}/manifest.json")), WINDOWS, files)
        self.assert_checksum(archive)

    def test_missing_expected_binary_keeps_the_output_unpublished(self):
        (self.binaries / "lmp").write_bytes(b"server and client")
        result = self.package(LINUX)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("lmp-conformance", result.stderr)
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
