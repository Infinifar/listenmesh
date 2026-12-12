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


VERSION = tomllib.loads((ROOT / "crates/lmp-core/Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
CORE = f"lmp-core-{VERSION}"
TAG = f"v{VERSION}"
ARTIFACT_DIR = "target/listenmesh-release-candidate"


class PrepareReleaseTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.repo = self.root / "repo"
        manifest = self.repo / "crates/lmp-core/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        shutil.copyfile(ROOT / "crates/lmp-core/Cargo.toml", manifest)
        self.git("init", "--quiet", "--object-format=sha1")
        self.git("add", "crates/lmp-core/Cargo.toml")
        self.git("commit", "-qm", "Release source")
        self.revision = self.git("rev-parse", "HEAD")
        self.git("tag", "-a", TAG, "-m", "Release")
        self.linux_archive = f"listenmesh-cli-{self.revision[:12]}-x86_64-linux-gnu.tar.gz"
        self.windows_archive = f"listenmesh-cli-{self.revision[:12]}-x86_64-windows-msvc.zip"
        self.target = self.root / "target"
        self.output = self.root / "candidate"
        self.binaries = self.root / "binaries"
        self.binaries.mkdir()
        for name in ("lmp", "lmp-conformance", "lmp.exe"):
            (self.binaries / name).write_bytes(name.encode())
        self.linux = self.target / "listenmesh-cli-linux"
        self.windows = self.target / "listenmesh-cli-windows"
        package(self.binaries, self.linux, LINUX, self.revision)
        package(self.binaries, self.windows, WINDOWS, self.revision)
        self.core = self.target / "listenmesh-lmp-core"
        self.core.mkdir()
        self.make_crate(self.revision)

        windows_archive = self.windows / self.windows_archive
        with ZipFile(windows_archive) as bundle:
            manifest = json.loads(bundle.read(f"{windows_archive.stem}/manifest.json"))
        results = self.target / "listenmesh-windows-results"
        results.mkdir()
        self.receipt = results / "summary.json"
        self.summary = {
            "revision": self.revision, "windows_version": "10.0.19045.0", "passed": 2,
            "suites": [{"exit_code": 0, "failed": 0, "passed": 2}],
            "release_cli": {
                "archive": self.windows_archive,
                "archive_sha256": sha256(windows_archive.read_bytes()).hexdigest(),
                "executable_sha256": manifest["files"]["lmp.exe"], "target": WINDOWS,
                "passed_scenarios": [
                    "a_killed_server_recovers_within_its_revision_window",
                    "rooms_recover_after_a_node_crash_and_move_to_the_new_owner",
                ],
            },
        }
        self.write_receipt()
        self.artifact = self.root / "gitlab-artifact.zip"
        self.staged = self.root / "github-assets"

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=ListenMesh CI", "-c", "user.email=ci@example.invalid",
             "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
            cwd=self.repo, text=True,
        ).strip()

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
        (self.core / "source-revision.txt").write_text(self.revision + "\n")

    def write_receipt(self):
        self.receipt.write_text(json.dumps(self.summary), encoding="utf-8-sig")

    def assemble(self):
        return subprocess.run(
            [sys.executable, "-B", ROOT / "tools/prepare_release.py", self.target, self.output, self.revision],
            capture_output=True, text=True,
        )

    def assemble_candidate(self):
        result = self.assemble()
        self.assertEqual(result.returncode, 0, result.stderr)

    def bundle_candidate(self):
        with ZipFile(self.artifact, "w") as bundle:
            bundle.write(self.output, ARTIFACT_DIR)
            for path in self.output.iterdir():
                bundle.write(path, f"{ARTIFACT_DIR}/{path.name}")

    def stage(self, tag=TAG):
        return subprocess.run(
            [sys.executable, "-B", ROOT / "tools/stage_github_release.py", self.artifact, self.staged, tag],
            cwd=self.repo, capture_output=True, text=True,
        )

    def assert_stage_rejected(self, message, tag=TAG):
        result = self.stage(tag)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(message, result.stderr)
        self.assertFalse(self.staged.exists())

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
        self.assertEqual(manifest["revision"], self.revision)
        self.assertEqual(manifest["version"], VERSION)
        self.assertEqual(manifest["windows_native"]["passed"], 2)
        files = {}
        for path in (self.linux / self.linux_archive, self.windows / self.windows_archive, self.core / f"{CORE}.crate"):
            contents = path.read_bytes()
            self.assertEqual((self.output / path.name).read_bytes(), contents)
            files[path.name] = sha256(contents).hexdigest()
        self.assertEqual(manifest["files"], files)
        files[manifest_path.name] = sha256(manifest_path.read_bytes()).hexdigest()
        self.assertEqual(set((self.output / "SHA256SUMS").read_text().splitlines()),
                         {f"{value}  {name}" for name, value in files.items()})

    def test_rejects_a_cli_manifest_with_a_different_full_revision(self):
        shutil.rmtree(self.linux)
        different_revision = self.revision[:-1] + ("0" if self.revision[-1] != "0" else "1")
        package(self.binaries, self.linux, LINUX, different_revision)
        self.assert_rejected("CLI archive manifest does not match")

    def test_rejects_a_crate_built_from_a_different_commit(self):
        self.make_crate("cd" * 20)
        self.assert_rejected("expected clean Git commit")

    def test_rejects_a_windows_receipt_for_a_different_executable(self):
        self.summary["release_cli"]["executable_sha256"] = "00" * 32
        self.write_receipt()
        self.assert_rejected("Windows native results do not match")

    def test_uses_integer_suite_counts_for_a_powershell_total(self):
        self.summary["passed"] = 2.0
        self.write_receipt()
        self.assemble_candidate()
        manifest = json.loads((self.output / "release-manifest.json").read_text())
        count = manifest["windows_native"]["passed"]
        self.assertIs(type(count), int)
        self.assertEqual(count, 2)

    def test_rejects_a_fractional_count_even_when_the_windows_totals_agree(self):
        self.summary["passed"] = 2.5
        self.summary["suites"][0]["passed"] = 2.5
        self.write_receipt()
        self.assert_rejected("Windows native results do not match")

    def test_rejects_a_damaged_archive(self):
        archive = self.windows / self.windows_archive
        archive.write_bytes(archive.read_bytes() + b"changed")
        self.assert_rejected("Archive SHA-256 mismatch")

    def test_stages_gitlab_archive_for_its_exact_annotated_tag(self):
        self.assemble_candidate()
        self.bundle_candidate()
        (self.repo / "crates/lmp-core/Cargo.toml").write_text('[package]\nname = "lmp-core"\nversion = "99.0.0"\n')
        result = self.stage()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual({path.name: path.read_bytes() for path in self.staged.iterdir()},
                         {path.name: path.read_bytes() for path in self.output.iterdir()})

    def test_rejects_an_incorrect_version_tag_on_the_right_commit(self):
        self.assemble_candidate()
        self.bundle_candidate()
        self.git("tag", "v99.0.0")
        self.assert_stage_rejected("tag does not match the packaged version", "v99.0.0")

    def test_rejects_a_release_tag_with_the_same_version_on_another_commit(self):
        self.assemble_candidate()
        self.bundle_candidate()
        self.git("commit", "--allow-empty", "-qm", "A different source commit")
        self.git("tag", "wrong-release")
        self.assert_stage_rejected("candidate revision does not match the tag", "wrong-release")

    def test_requires_a_tag_even_if_a_branch_has_the_right_commit(self):
        self.assemble_candidate()
        self.bundle_candidate()
        self.git("branch", "untagged-release")
        self.assert_stage_rejected("Cannot resolve Git tag", "untagged-release")

    def test_rejects_a_tampered_release_asset_before_staging(self):
        self.assemble_candidate()
        archive = self.output / self.windows_archive
        archive.write_bytes(archive.read_bytes() + b"changed after assembly")
        self.bundle_candidate()
        self.assert_stage_rejected("Candidate SHA-256 checksums do not match")

    def test_rejects_a_rehashed_receipt_for_a_different_windows_executable(self):
        self.assemble_candidate()
        path = self.output / "release-manifest.json"
        manifest = json.loads(path.read_text())
        manifest["windows_native"]["executable_sha256"] = "00" * 32
        path.write_text(json.dumps(manifest, indent=2) + "\n")
        checksums = {**manifest["files"], path.name: sha256(path.read_bytes()).hexdigest()}
        (self.output / "SHA256SUMS").write_text(
            "".join(f"{checksums[name]}  {name}\n" for name in sorted(checksums)),
        )
        self.bundle_candidate()
        self.assert_stage_rejected("Windows native results do not match")

    def test_rejects_unexpected_members_in_the_gitlab_zip(self):
        self.assemble_candidate()
        self.bundle_candidate()
        with ZipFile(self.artifact, "a") as bundle:
            bundle.writestr(f"{ARTIFACT_DIR}/unverified.txt", "extra file")
        self.assert_stage_rejected("Unexpected GitLab archive members")


if __name__ == "__main__":
    unittest.main()
