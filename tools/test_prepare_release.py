"""Exercise release assembly with the package formats used by GitLab."""

from hashlib import sha256
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import tomllib
import unittest
from zipfile import ZipFile

from package_cli import LINUX, ROOT, WINDOWS, package


REVISION = "ab" * 20
VERSION = tomllib.loads((ROOT / "crates/lmp-core/Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
CORE = f"lmp-core-{VERSION}"
LINUX_ARCHIVE = f"listenmesh-cli-{REVISION[:12]}-{LINUX}.tar.gz"
WINDOWS_ARCHIVE = f"listenmesh-cli-{REVISION[:12]}-{WINDOWS}.zip"


class PrepareReleaseTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.target = self.root / "target"
        self.output = self.root / "candidate"
        self.binaries = self.root / "binaries"
        self.binaries.mkdir()
        for name in ("lmp", "lmp-conformance", "lmp.exe"):
            (self.binaries / name).write_bytes(name.encode())
        self.linux = self.target / "listenmesh-cli-linux"
        self.windows = self.target / "listenmesh-cli-windows"
        package(self.binaries, self.linux, LINUX, REVISION)
        package(self.binaries, self.windows, WINDOWS, REVISION)
        self.core = self.target / "listenmesh-lmp-core"
        self.core.mkdir()
        self.make_crate(REVISION)

        windows_archive = self.windows / WINDOWS_ARCHIVE
        with ZipFile(windows_archive) as bundle:
            manifest = json.loads(bundle.read(f"{windows_archive.stem}/manifest.json"))
        results = self.target / "listenmesh-windows-results"
        results.mkdir()
        self.receipt = results / "summary.json"
        self.summary = {
            "revision": REVISION, "windows_version": "10.0.19045.0", "passed": 2,
            "suites": [{"exit_code": 0, "failed": 0, "passed": 2}],
            "release_cli": {
                "archive": WINDOWS_ARCHIVE,
                "archive_sha256": sha256(windows_archive.read_bytes()).hexdigest(),
                "executable_sha256": manifest["files"]["lmp.exe"], "target": WINDOWS,
                "passed_scenarios": [
                    "a_killed_server_recovers_within_its_revision_window",
                    "rooms_recover_after_a_node_crash_and_move_to_the_new_owner",
                ],
            },
        }
        self.write_receipt()

    def make_crate(self, revision):
        path = self.core / f"{CORE}.crate"
        files = {name: b"fixture" for name in (
            "Cargo.lock", "Cargo.toml.orig", "LICENSE-APACHE", "LICENSE-MIT", "README.md", "src/lib.rs",
        )}
        files[".cargo_vcs_info.json"] = json.dumps({"git": {"sha1": revision}}).encode()
        files["Cargo.toml"] = f'[package]\nname = "lmp-core"\nversion = "{VERSION}"\n'.encode()
        with tarfile.open(path, "w:gz") as bundle:
            for name, data in files.items():
                member = tarfile.TarInfo(f"{CORE}/{name}")
                member.size = len(data)
                bundle.addfile(member, io.BytesIO(data))
        (self.core / "SHA256SUMS").write_text(f"{sha256(path.read_bytes()).hexdigest()}  {path.name}\n")
        (self.core / "source-revision.txt").write_text(REVISION + "\n")

    def write_receipt(self):
        self.receipt.write_text(json.dumps(self.summary), encoding="utf-8-sig")

    def assemble(self):
        return subprocess.run(
            [sys.executable, "-B", ROOT / "tools/prepare_release.py", self.target, self.output, REVISION],
            capture_output=True, text=True,
        )

    def assert_rejected(self, message):
        result = self.assemble()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(message, result.stderr)
        self.assertFalse(self.output.exists())

    def test_stages_the_exact_three_artifacts_and_their_checksums(self):
        result = self.assemble()
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest_path = self.output / "release-manifest.json"
        manifest = json.loads(manifest_path.read_text())
        self.assertEqual(manifest["revision"], REVISION)
        self.assertEqual(manifest["version"], VERSION)
        self.assertEqual(manifest["windows_native"]["passed"], 2)
        files = {}
        for path in (self.linux / LINUX_ARCHIVE, self.windows / WINDOWS_ARCHIVE, self.core / f"{CORE}.crate"):
            contents = path.read_bytes()
            self.assertEqual((self.output / path.name).read_bytes(), contents)
            files[path.name] = sha256(contents).hexdigest()
        self.assertEqual(manifest["files"], files)
        files[manifest_path.name] = sha256(manifest_path.read_bytes()).hexdigest()
        self.assertEqual(set((self.output / "SHA256SUMS").read_text().splitlines()),
                         {f"{value}  {name}" for name, value in files.items()})

    def test_rejects_a_cli_manifest_with_a_different_full_revision(self):
        shutil.rmtree(self.linux)
        package(self.binaries, self.linux, LINUX, REVISION[:12] + "cd" * 14)
        self.assert_rejected("CLI archive manifest does not match")

    def test_rejects_a_crate_built_from_a_different_commit(self):
        self.make_crate("cd" * 20)
        self.assert_rejected("expected clean Git commit")

    def test_rejects_a_windows_receipt_for_a_different_executable(self):
        self.summary["release_cli"]["executable_sha256"] = "00" * 32
        self.write_receipt()
        self.assert_rejected("Windows native results do not match")

    def test_rejects_a_damaged_archive(self):
        archive = self.windows / WINDOWS_ARCHIVE
        archive.write_bytes(archive.read_bytes() + b"changed")
        self.assert_rejected("Archive SHA-256 mismatch")


if __name__ == "__main__":
    unittest.main()
