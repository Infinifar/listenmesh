"""Test the stage-to-dependency-manager handoff without contacting a registry."""

from pathlib import Path
from tempfile import TemporaryDirectory
import json
import stat
import subprocess
import unittest
from unittest.mock import patch
from xml.etree import ElementTree as ET
from zipfile import ZipFile

import prepare_mobile_distribution as dist
from prepare_release import checksum_manifest, digest
from test_verify_mobile_sdk import archive, android_entries, ios_entries


class DistributionTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        self.repo = root / "checkout"
        self.repo.mkdir()
        self.enterContext(patch.object(dist, "ROOT", self.repo))
        self.git("init", "--quiet")
        crate = self.repo / "crates/lmp-core/Cargo.toml"
        crate.parent.mkdir(parents=True)
        crate.write_text('[package]\nname = "lmp-core"\nversion = "0.1.3"\n')
        self.git("add", ".")
        self.git("commit", "-qm", "Source")
        self.git("tag", "v0.1.3")
        self.git("tag", "v0.1.4")
        source = self.git("rev-parse", "HEAD")
        self.git("commit", "--allow-empty", "-qm", "Packaging")
        self.staged = root / "staged"
        self.staged.mkdir()
        self.output = root / "dist"
        self.aar = self.staged / "listenmesh-sdk-android-0.1.3.aar"
        self.ios = self.staged / "listenmesh-sdk-ios-0.1.3.zip"
        self.aar.write_bytes(archive(android_entries()))
        self.ios.write_bytes(archive(ios_entries()))
        self.receipt = self.staged / "SDK-PROVENANCE.json"
        self.sums = self.staged / "SDK-SHA256SUMS"
        self.details = {"tag": "v0.1.3", "source_revision": source, "tooling_revision": self.git("rev-parse", "HEAD")}
        self.seal()

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=ListenMesh CI", "-c", "user.email=ci@example.invalid",
             "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
            cwd=self.repo, text=True,
        ).strip()

    def seal(self, **overrides):
        files = {p.name: digest(p) for p in (self.aar, self.ios)}
        details = {**self.details, "files": files, **overrides}
        self.receipt.write_text(json.dumps(details, indent=2, sort_keys=True) + "\n")
        checksums = {**details["files"], self.receipt.name: digest(self.receipt)}
        self.sums.write_bytes(checksum_manifest(checksums).encode("ascii"))

    def prepare(self):
        dist.prepare(self.staged, self.output, "v0.1.3")

    def test_maven_layout_versions_transitive_dependencies_and_sidecars(self):
        self.prepare()
        repo = self.output / "maven"
        prefix = "io/github/infinifar/listenmesh-android/0.1.3/listenmesh-android-0.1.3"
        self.assertEqual((repo / f"{prefix}.aar").read_bytes(), self.aar.read_bytes())
        pom = ET.parse(repo / f"{prefix}.pom")
        self.assertEqual(pom.findtext("{*}groupId"), "io.github.infinifar")
        self.assertEqual(pom.findtext("{*}artifactId"), "listenmesh-android")
        self.assertEqual(pom.findtext("{*}version"), "0.1.3")
        self.assertEqual(pom.findtext("{*}packaging"), "aar")
        gradle = dist.GRADLE.read_text()
        deps = {}
        for dep in pom.findall("{*}dependencies/{*}dependency"):
            coordinate = ":".join(dep.findtext("{*}" + name) for name in ("groupId", "artifactId", "version"))
            kind = dep.findtext("{*}type")
            self.assertIn('"' + coordinate + ("@aar" if kind == "aar" else "") + '"', gradle)
            deps[dep.findtext("{*}artifactId")] = (kind, dep.findtext("{*}scope"))
        self.assertEqual(deps["jna"], ("aar", "runtime"))
        self.assertEqual(deps["media3-exoplayer"][1], "compile")
        self.assertEqual(deps["okhttp"][1], "compile")
        expected = {}
        for ext in ("aar", "pom"):
            path = f"{prefix}.{ext}"
            expected[path] = (repo / path).read_bytes()
            expected[path + ".sha256"] = (digest(repo / path) + "\n").encode()
        with ZipFile(self.output / "release/listenmesh-sdk-android-0.1.3-maven.zip") as bundle:
            self.assertEqual({p: bundle.read(p) for p in bundle.namelist()}, expected)

    def test_swiftpm_only_framework_in_binary_and_exact_checksum(self):
        self.prepare()
        release = self.output / "release"
        binary = release / "listenmesh-sdk-ios-0.1.3.xcframework.zip"
        with ZipFile(binary) as bundle:
            expected = {k: v for k, v in ios_entries().items() if k.startswith("ListenMesh.xcframework/")}
            self.assertEqual({k: bundle.read(k) for k in bundle.namelist()}, expected)
            for entry in bundle.infolist():
                if entry.filename.endswith(".framework/ListenMesh"):
                    self.assertTrue(entry.external_attr >> 16 & stat.S_IXUSR)
        manifest = (self.output / "swiftpm/Package.swift").read_text()
        url = "https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/" + binary.name
        self.assertIn(f'url: "{url}", checksum: "{digest(binary)}"', manifest)
        self.assertNotIn('path: "', manifest)
        with ZipFile(release / "listenmesh-sdk-ios-0.1.3-swiftpm.zip") as bundle:
            self.assertEqual(set(bundle.namelist()), {"Package.swift", "LICENSE-APACHE", "LICENSE-MIT"})
            self.assertEqual(bundle.read("Package.swift").decode(), manifest)

    def test_release_receipt_determinism_and_no_replacement(self):
        initial = {p: digest(p) for p in self.staged.iterdir()}
        self.prepare()
        release = self.output / "release"
        receipt = release / "SDK-DISTRIBUTION.json"
        checksums = release / "SDK-DISTRIBUTION-SHA256SUMS"
        hashes = {p.name: digest(p) for p in release.glob("*.zip")}
        info = json.loads(receipt.read_text())
        self.assertEqual(info["distribution"], hashes)
        self.assertEqual(info["files"], {p.name: initial[p] for p in (self.aar, self.ios)})
        for key, value in self.details.items():
            self.assertEqual(info[key], value)
        self.assertEqual(checksums.read_text(), checksum_manifest({**hashes, receipt.name: digest(receipt)}))
        with self.assertRaises(FileExistsError):
            self.prepare()
        second = self.output.with_name("second")
        dist.prepare(self.staged, second, "v0.1.3")
        self.assertEqual((second / "release" / checksums.name).read_bytes(), checksums.read_bytes())
        self.assertEqual(initial, {p: digest(p) for p in self.staged.iterdir()})

    def test_reject_mixed_commits_wrong_tag_or_dirty_tools(self):
        for key, bad in (("tag", "v0.1.4"), ("source_revision", self.details["tooling_revision"]),
                         ("tooling_revision", self.details["source_revision"])):
            self.seal(**{key: bad})
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "revision mismatch"):
                self.prepare()
        self.seal()
        with self.assertRaisesRegex(ValueError, "crate version"):
            dist.prepare(self.staged, self.output, "v0.1.4")
        (self.repo / "crates/lmp-core/Cargo.toml").write_text("modified")
        with self.assertRaisesRegex(ValueError, "Dirty"):
            self.prepare()
        self.assertFalse(self.output.exists())

    def test_reject_tampering_even_if_the_manifest_is_rewritten(self):
        self.sums.write_text("invalid\n")
        with self.assertRaisesRegex(ValueError, "checksum manifest"):
            self.prepare()
        self.seal()
        with ZipFile(self.ios, "a") as bundle:
            bundle.writestr("payload.swift", b"extra")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.prepare()
        self.seal()
        with self.assertRaisesRegex(ValueError, "Unexpected"):
            self.prepare()
        self.assertFalse(self.output.exists())

    def test_reject_invalid_hash_extra_file_and_symlink(self):
        self.seal(files={self.aar.name: None, self.ios.name: digest(self.ios)})
        with self.assertRaisesRegex(ValueError, "file list"):
            self.prepare()
        self.seal()
        extra = self.staged / "old.aar"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "four regular files"):
            self.prepare()
        extra.unlink()
        copy = self.output.parent / "copy.aar"
        self.aar.rename(copy)
        self.aar.symlink_to(copy)
        with self.assertRaisesRegex(ValueError, "four regular files"):
            self.prepare()
        self.assertFalse(self.output.exists())

    def test_reject_duplicate_provenance_fields_and_nested_output(self):
        with self.assertRaisesRegex(ValueError, "outside"):
            dist.prepare(self.staged, self.staged / "nested" / "dist", "v0.1.3")
        self.assertFalse((self.staged / "nested").exists())
        original = self.receipt.read_text()
        self.receipt.write_text('{"source_revision":"other",' + original[1:])
        files = {p.name: digest(p) for p in (self.aar, self.ios, self.receipt)}
        self.sums.write_bytes(checksum_manifest(files).encode("ascii"))
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            self.prepare()
        self.assertFalse(self.output.exists())

    def test_preview_is_not_a_verified_distribution(self):
        for platform, path in (("android", self.aar), ("ios", self.ios)):
            output = self.output / platform
            dist.prepare(path, output, "0.1.3", preview=platform)
            self.assertTrue((output / ("maven" if platform == "android" else "swiftpm")).is_dir())
            self.assertFalse(list((output / "release").glob("SDK-*")))
        with self.assertRaisesRegex(ValueError, "stable"):
            dist.prepare(self.aar, self.output / "bad", "../bad", preview="android")

    def test_unsupported_gradle_declarations_stop_distribution(self):
        source = dist.GRADLE.read_text()
        override = self.output.parent / "build.gradle.kts"
        for invalid in (source.replace("@aar", ""), source.replace("api(", "api(libs.")):
            override.write_text(invalid)
            with patch.object(dist, "GRADLE", override), self.assertRaises(ValueError):
                self.prepare()
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
