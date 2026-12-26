"""Check the mobile binary handoff between the two CI systems."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from zipfile import ZipFile

from prepare_release import digest
from stage_mobile_sdk import stage


class MobileSdkTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.source = patch("stage_mobile_sdk.tagged_source",
                            return_value=("a" * 40, {"version": "0.1.3", "name": "lmp-core"}))
        self.source.start()
        self.addCleanup(self.source.stop)
        self.android = root / "android"
        self.ios = root / "ios"
        self.output = root / "release"
        for source in (self.android, self.ios):
            source.mkdir()
            (source / "revision").write_text("a" * 40 + "\n")
        self.aar = self.android / "listenmesh.aar"
        self.swift = self.ios / "listenmesh-ios.zip"
        self.write(self.aar, ["classes.jar", "AndroidManifest.xml", "proguard.txt",
                              "jni/arm64-v8a/liblmp_ffi.so", "jni/x86_64/liblmp_ffi.so"])
        self.entries = ["Package.swift", "LICENSE-APACHE", "LICENSE-MIT", "ListenMesh.xcframework/Info.plist"]
        for variant in ("", "-simulator"):
            base = f"ListenMesh.xcframework/ios-arm64{variant}/ListenMesh.framework/"
            self.entries += [base + "ListenMesh",
                             base + f"Modules/ListenMesh.swiftmodule/arm64-apple-ios{variant}.swiftinterface"]
        self.write(self.swift, self.entries)

    def write(self, path, names):
        with ZipFile(path, "w") as bundle:
            for name in names:
                bundle.writestr(name, b"fixture")
        (path.parent / "SHA256SUMS").write_text(f"{digest(path)}  {path.name}\n")

    def collect(self, version="v0.1.3"):
        stage(self.android, self.ios, self.output, version)

    def test_collect_exact_archives(self):
        self.collect()
        expected = ""
        for source, name in ((self.aar, "listenmesh-sdk-android-0.1.3.aar"),
                             (self.swift, "listenmesh-sdk-ios-0.1.3.zip")):
            self.assertEqual((self.output / name).read_bytes(), source.read_bytes())
            expected += f"{digest(source)}  {name}\n"
        self.assertEqual((self.output / "SDK-SHA256SUMS").read_text(), expected)
        with self.assertRaises(FileExistsError):
            self.collect()

    def test_reject_mixed_sources(self):
        (self.ios / "revision").write_text("b" * 40)
        with self.assertRaisesRegex(ValueError, "not built from"):
            self.collect()
        self.assertFalse(self.output.exists())

    def test_reject_mismatched_version(self):
        with self.assertRaisesRegex(ValueError, "tag"):
            self.collect("v0.1.4")

    def test_reject_changed_aar(self):
        self.aar.write_bytes(b"different")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.collect()

    def test_reject_incomplete_and_source_packages(self):
        for entries in (self.entries[:-1], self.entries + ["Sources/ListenMesh.swift"]):
            self.write(self.swift, entries)
            with self.assertRaises(ValueError):
                self.collect()
            self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
