"""Validate mobile release ZIPs, including nested Android and iOS metadata."""

from io import BytesIO
from pathlib import Path
import plistlib
import stat
import unittest
from zipfile import ZipFile, ZipInfo

from verify_mobile_sdk import verify_contents


DEVICE = "ListenMesh.xcframework/ios-arm64/ListenMesh.framework"
SIMULATOR = "ListenMesh.xcframework/ios-arm64-simulator/ListenMesh.framework"
INFO = "ListenMesh.xcframework/Info.plist"


def archive(entries):
    result = BytesIO()
    with ZipFile(result, "w") as output:
        for name, content in entries.items():
            output.writestr(name, content)
    return result.getvalue()


def android_entries(**extra_classes):
    package = "io/github/infinifar/listenmesh/"
    jar = archive({package + "RoomClient.class": b"client", package + "PlayerAdapter.class": b"adapter",
                   **extra_classes})
    return {"classes.jar": jar, "AndroidManifest.xml": b"<manifest/>", "proguard.txt": b"rules",
            "jni/arm64-v8a/liblmp_ffi.so": b"arm64", "jni/x86_64/liblmp_ffi.so": b"x86_64"}


def ios_entries(version="0.1.3"):
    template = Path(__file__).resolve().parents[1] / "sdk/ios/binary/Package.swift"
    entries = {"Package.swift": template.read_bytes(), "LICENSE-APACHE": b"apache", "LICENSE-MIT": b"mit"}
    libraries = []
    for base, suffix, platform in ((DEVICE, "", "iPhoneOS"), (SIMULATOR, "-simulator", "iPhoneSimulator")):
        lib = {"LibraryIdentifier": "ios-arm64" + suffix, "LibraryPath": "ListenMesh.framework",
               "BinaryPath": "ListenMesh.framework/ListenMesh", "SupportedArchitectures": ["arm64"],
               "SupportedPlatform": "ios"}
        if suffix:
            lib["SupportedPlatformVariant"] = "simulator"
        libraries.append(lib)
        entries[f"{base}/Info.plist"] = plistlib.dumps({
            "CFBundlePackageType": "FMWK", "CFBundleSupportedPlatforms": [platform],
            "CFBundleShortVersionString": version, "CFBundleExecutable": "ListenMesh",
        }, fmt=plistlib.FMT_BINARY)
        entries[f"{base}/Headers/ListenMesh.h"] = b"header"
        entries[f"{base}/Modules/module.modulemap"] = b"module"
        entries[f"{base}/ListenMesh"] = b"binary"
        entries[f"{base}/Modules/ListenMesh.swiftmodule/arm64-apple-ios{suffix}.swiftinterface"] = b"interface"
    entries[INFO] = plistlib.dumps({"CFBundlePackageType": "XFWK", "AvailableLibraries": libraries})
    return entries


class ArchiveTest(unittest.TestCase):
    def check(self, entries, platform="ios"):
        verify_contents(BytesIO(archive(entries)), platform, "0.1.3")

    def test_valid_archives(self):
        self.check(ios_entries())
        self.check({**android_entries(), "jni/": b"", "R.txt": b""}, "android")

    def test_special_files_are_rejected_even_with_expected_names(self):
        for mode in (stat.S_IFLNK, stat.S_IFIFO, stat.S_IFDIR, stat.S_IFSOCK):
            with self.subTest(mode=mode), self.assertRaisesRegex(ValueError, "Unsafe"):
                entries = ios_entries()
                name = ZipInfo(f"{DEVICE}/ListenMesh")
                name.external_attr = (mode | 0o755) << 16
                entries[name] = entries.pop(name.filename)
                self.check(entries)

    def test_unsafe_and_duplicate_paths(self):
        for path in ("C:/a", "c:relative", "/root", "a/../b", "a\\b", "a//b", "./a", "package.swift"):
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, "Unsafe"):
                self.check({**ios_entries(), path: b"x"})

    def test_unexpected_source_including_compiled_module(self):
        for ext in ("SWIFT", "kt", "java", "m", "mm", "rs", "c", "cc", "CPP", "swiftmodule"):
            with self.subTest(ext=ext), self.assertRaisesRegex(ValueError, "Unexpected"):
                self.check({**ios_entries(), f"{DEVICE}/Modules/ListenMesh.swiftmodule/file.{ext}": b"x"})
        with self.assertRaisesRegex(ValueError, "Unexpected"):
            self.check(android_entries(**{"io/github/infinifar/listenmesh/Code.JAVA": b"x"}), "android")

    def test_manifest_must_match_binary_template(self):
        with self.assertRaisesRegex(ValueError, "Package.swift"):
            self.check({**ios_entries(), "Package.swift": b"// other package"})

    def test_both_slices_require_headers_module_and_metadata(self):
        for base in (DEVICE, SIMULATOR):
            for member in ("Headers/ListenMesh.h", "Modules/module.modulemap", "Info.plist"):
                with self.subTest(base=base, member=member), self.assertRaisesRegex(ValueError, "Missing"):
                    entries = ios_entries()
                    del entries[f"{base}/{member}"]
                    self.check(entries)

    def test_malformed_or_inconsistent_plists(self):
        entries = ios_entries()
        root = plistlib.loads(entries[INFO])
        root["AvailableLibraries"][1]["SupportedArchitectures"] = ["x86_64"]
        for name, value in ((INFO, b"broken"), (INFO, plistlib.dumps(root)),
                            (f"{DEVICE}/Info.plist", entries[f"{SIMULATOR}/Info.plist"]),
                            (f"{SIMULATOR}/Info.plist", ios_entries("0.1.4")[f"{SIMULATOR}/Info.plist"])):
            with self.subTest(name=name), self.assertRaises(ValueError):
                self.check({**entries, name: value})

    def test_corrupt_payloads_in_outer_and_nested_zip(self):
        # Keep the central directory intact, then alter only the stored payload.
        entries = android_entries()
        damaged_jar = entries["classes.jar"].replace(b"client", b"broken", 1)
        with self.assertRaisesRegex(ValueError, "CRC"):
            self.check({**entries, "classes.jar": damaged_jar}, "android")
        damaged_sdk = archive(ios_entries()).replace(b"apache", b"broken", 1)
        with self.assertRaisesRegex(ValueError, "CRC"):
            verify_contents(BytesIO(damaged_sdk), "ios", "0.1.3")


if __name__ == "__main__":
    unittest.main()
