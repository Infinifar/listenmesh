"""Check the mobile binary handoff between the two CI systems."""

import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from zipfile import ZipFile

from prepare_release import digest
from record_mobile_sdk import record
from stage_mobile_sdk import stage
from test_verify_mobile_sdk import android_entries, ios_entries


class MobileSdkTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.repo = root / "checkout"
        self.repo.mkdir()
        self.git("init", "--quiet")
        manifest = self.repo / "crates/lmp-core/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text('[package]\nname = "lmp-core"\nversion = "0.1.3"\n')
        self.git("add", ".")
        self.git("commit", "-qm", "Source")
        self.git("tag", "v0.1.3")
        self.git("tag", "v0.1.4")
        self.source_revision = self.git("rev-parse", "HEAD")
        self.source = root / "source"
        self.git("worktree", "add", "-q", "--detach", str(self.source), "v0.1.3")
        self.git("commit", "--allow-empty", "-qm", "Packaging")
        self.tooling_revision = self.git("rev-parse", "HEAD")
        for module in ("record_mobile_sdk", "stage_mobile_sdk"):
            target = patch(f"{module}.ROOT", self.repo)
            target.start()
            self.addCleanup(target.stop)
        self.android = root / "android"
        self.ios = root / "ios"
        self.output = root / "release"
        self.android.mkdir()
        self.ios.mkdir()
        self.aar = self.android / "listenmesh.aar"
        self.swift = self.ios / "listenmesh-ios.zip"
        for platform, path, entries in (("android", self.aar, android_entries()), ("ios", self.swift, ios_entries())):
            with ZipFile(path, "w") as bundle:
                for name, data in entries.items():
                    bundle.writestr(name, data)
            record(platform, self.source, path.parent)

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=ListenMesh CI", "-c", "user.email=ci@example.invalid",
             "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
            cwd=self.repo, text=True,
        ).strip()

    def collect(self, version="v0.1.3"):
        # Resolve the real tag in the fixture repository.
        from contextlib import chdir
        with chdir(self.repo):
            stage(self.android, self.ios, self.output, version)

    def test_collect_exact_archives(self):
        self.collect()
        manifest = self.output / "SDK-PROVENANCE.json"
        provenance = json.loads(manifest.read_text())
        self.assertEqual(provenance["source_revision"], self.source_revision)
        self.assertEqual(provenance["tooling_revision"], self.tooling_revision)
        self.assertNotEqual(self.tooling_revision, self.source_revision)
        expected = f"{digest(manifest)}  SDK-PROVENANCE.json\n"
        for source, name in ((self.aar, "listenmesh-sdk-android-0.1.3.aar"),
                             (self.swift, "listenmesh-sdk-ios-0.1.3.zip")):
            self.assertEqual((self.output / name).read_bytes(), source.read_bytes())
            self.assertEqual(provenance["files"][name], digest(source))
            expected += f"{digest(source)}  {name}\n"
        self.assertEqual((self.output / "SDK-SHA256SUMS").read_text(), expected)
        with self.assertRaises(FileExistsError):
            self.collect()

    def test_reject_mixed_sources(self):
        record("ios", self.repo, self.ios)
        with self.assertRaisesRegex(ValueError, "not built from"):
            self.collect()
        self.assertFalse(self.output.exists())

    def test_reject_wrong_or_missing_build_record(self):
        path = self.ios / "provenance.json"
        receipt = json.loads(path.read_text())
        for key, value in (("tooling_revision", self.source_revision), ("tooling_revision", None),
                           ("sha256", "a" * 64), ("platform", "android"), ("version", "0.1.4")):
            path.write_text(json.dumps({**receipt, key: value}))
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                self.collect()
        path.unlink()
        with self.assertRaises(FileNotFoundError):
            self.collect()
        self.assertFalse(self.output.exists())

    def test_reject_dirty_checkouts(self):
        (self.repo / "sdk").mkdir()
        (self.repo / "sdk/untracked.kt").touch()
        with self.assertRaisesRegex(ValueError, "Dirty"):
            self.collect()
        (self.source / "crates/lmp-core/Cargo.toml").write_text("")
        with self.assertRaisesRegex(ValueError, "Dirty"):
            record("ios", self.source, self.ios)

    def test_reject_mismatched_version(self):
        with self.assertRaisesRegex(ValueError, "tag"):
            self.collect("v0.1.4")

    def test_reject_changed_aar(self):
        self.aar.write_bytes(b"different")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.collect()

    def test_stage_revalidates_archive_after_handoff(self):
        with ZipFile(self.swift, "a") as archive:
            archive.writestr("Sources/ListenMesh.swift", b"unexpected")
        checksum = digest(self.swift)
        (self.ios / "SHA256SUMS").write_text(f"{checksum}  {self.swift.name}\n")
        receipt = self.ios / "provenance.json"
        receipt.write_text(json.dumps({**json.loads(receipt.read_text()), "sha256": checksum}))
        with self.assertRaisesRegex(ValueError, "Unexpected"):
            self.collect()
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
