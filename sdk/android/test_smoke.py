"""Exercise the Android AAR and APK checks with isolated fixtures."""

from contextlib import nullcontext
from io import BytesIO
import os
from pathlib import Path
import shutil
import struct
import subprocess
from tempfile import TemporaryDirectory
from threading import Event
import unittest
from unittest.mock import Mock, patch
from zipfile import ZIP_DEFLATED, ZIP_STORED, ZipFile

import package
import room_pair
import smoke


class RoomPairTest(unittest.TestCase):
    def test_both_tunnels_precede_playback_and_late_guest_waits_for_render(self):
        catalog = Mock(first_play=Event(), upstream=None)
        forwards = set()
        order = []

        def run(command, *, stdout, **kwargs):
            who = command[1]
            if command[2] == "reverse" and command[3] != "--remove":
                forwards.add((who, command[3]))
            if "instrument" in command:
                self.assertEqual(len(forwards), 4)
                order.append(who)
                if who == "host":
                    self.assertIn("solo", command)
                    catalog.first_play.set()
                else:
                    self.assertTrue(catalog.first_play.is_set())
                recovery = 1 if who == "guest" else 0
                print(f"INSTRUMENTATION_RESULT: pair={who} 1200 {recovery}", file=stdout)
                print("INSTRUMENTATION_CODE: -1", file=stdout, flush=True)

        devices = [["adb", "guest"], ["adb", "host"]]
        with TemporaryDirectory() as tmp, patch.object(subprocess, "run", run), \
                patch.object(room_pair, "room_service", return_value=nullcontext("42")), \
                patch.object(room_pair, "music_server", return_value=nullcontext((8080, catalog))):
            self.assertEqual(room_pair.session(None, devices, "app.apk", "app", None, Path(tmp),
                                               {}, None, devices[1]), devices[0])
        self.assertEqual(order, ["host", "guest"])
        catalog.verify.assert_called_once()

    def test_preparation_timeout_cleans_tunnels_and_package_without_launch(self):
        operations = []

        def timeout():
            raise TimeoutError("missing peer")

        with TemporaryDirectory() as temp, patch.object(subprocess, "run",
                lambda cmd, **kwargs: operations.append(cmd[2])):
            with self.assertRaisesRegex(TimeoutError, "missing peer"):
                room_pair.run_device(["adb", "device"], "app.apk", "app", "42",
                                     Path(temp), {}, 8080, before_start=timeout)
        self.assertEqual(operations, ["install", "reverse", "reverse", "reverse", "reverse", "uninstall"])

    def test_failed_cleanup_preserves_instrumentation_failure_and_log(self):
        operations = []

        def run(command, *, stdout, **kwargs):
            operations.append(command[2])
            if "instrument" in command:
                print("decoder failed", file=stdout, flush=True)
                raise subprocess.CalledProcessError(9, command)
            if "--remove" in command:
                raise subprocess.TimeoutExpired(command, 15)
            if "uninstall" in command:
                raise OSError("offline")

        with TemporaryDirectory() as temp, patch.object(subprocess, "run", run), patch("sys.stderr"):
            with self.assertRaises(subprocess.CalledProcessError) as error:
                room_pair.run_device(["adb", "device"], "app.apk", "app", "42", Path(temp), {}, 8080)
            self.assertEqual(error.exception.returncode, 9)
            self.assertIn("decoder failed", (Path(temp) / "pair-device.log").read_text())
            self.assertEqual(operations, ["install", "reverse", "reverse", "shell", "reverse", "reverse", "uninstall"])


def elf(machine, alignment, relro_size=None):
    header = struct.pack(
        "<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01", 3, machine, 1, 0, 64, 0, 0, 64, 56,
        1 if relro_size is None else 2, 0, 0, 0,
    )
    load = struct.pack("<II6Q", 1, 6, 0, 0, 0, 0, 32768, alignment)
    if relro_size is None:
        return header + load
    relro = struct.pack("<II6Q", 0x6474E552, 4, 0, 0, 0, 0, relro_size, 1)
    return header + load + relro


class AarTest(unittest.TestCase):
    def verify(self, *, arm_machine=183, omit=None, extra=None, module="listenmesh-android"):
        prefix = "io/github/infinifar/listenmesh/"
        classes = BytesIO()
        with ZipFile(classes, "w") as jar:
            jar.writestr(f"META-INF/{module}.kotlin_module", b"metadata")
            for name in ("RoomClient", "PlayerAdapter", *("example/" + a for a in package.ADAPTERS)):
                if name != omit:
                    jar.writestr(f"{prefix}{name}.class", b"class")
            if extra:
                jar.writestr(f"{prefix}{extra}.class", b"class")
            for license_file in package.LICENSES:
                jar.writestr(f"META-INF/listenmesh/{license_file}", (smoke.ROOT / license_file).read_bytes())
        aar = BytesIO()
        with ZipFile(aar, "w") as archive:
            archive.writestr("AndroidManifest.xml", b"<manifest />")
            archive.writestr("classes.jar", classes.getvalue())
            archive.writestr("proguard.txt", (package.LIBRARY / "consumer-rules.pro").read_bytes())
            archive.writestr("jni/arm64-v8a/liblmp_ffi.so", elf(arm_machine, 16384))
            archive.writestr("jni/x86_64/liblmp_ffi.so", elf(62, 16384))
        package.verify_aar(aar)

    def test_accepts_both_native_libraries_and_adapters(self):
        self.verify()

    def test_rejects_wrong_architecture_even_when_aligned(self):
        with self.assertRaisesRegex(ValueError, "Wrong ELF architecture"):
            self.verify(arm_machine=62)

    def test_rejects_missing_adapter(self):
        with self.assertRaisesRegex(KeyError, "RoomConnection"):
            self.verify(omit="example/RoomConnection")

    def test_rejects_missing_media3_source(self):
        with self.assertRaisesRegex(KeyError, "OpenSubsonicMedia3"):
            self.verify(omit="example/OpenSubsonicMedia3")

    def test_rejects_smoke_app_kotlin_module(self):
        with self.assertRaisesRegex(ValueError, "Kotlin module"):
            self.verify(module="listenmesh-android-smoke")

    def test_rejects_instrumentation_in_library(self):
        with self.assertRaisesRegex(ValueError, "SdkInstrumentation"):
            self.verify(extra="verification/SdkInstrumentation")

    def test_binary_consumer_does_not_copy_sdk_sources_or_native_files(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            aar = root / "published.aar"
            aar.write_bytes(b"release")
            with patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(1, "gradle")) as run:
                with self.assertRaises(subprocess.CalledProcessError):
                    smoke.build_app(None, root, root, {}, aar)
            self.assertIn("assembleRelease", run.call_args.args[0])
            app = root / "app"
            self.assertEqual((app / "listenmesh.aar").read_bytes(), aar.read_bytes())
            self.assertFalse((app / "src/main/jniLibs").exists())
            self.assertEqual({f.name for f in app.rglob("*.kt")},
                             {"Consumer.kt", "Media3Smoke.kt", "RoomPairSmoke.kt", "FixtureServer.kt",
                              "SdkInstrumentation.kt"})


class ApkAlignmentTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.output = self.root / "output"
        self.output.mkdir()
        self.sdk = self.root / "sdk"
        bindings = self.sdk / "kotlin/io/github/infinifar/listenmesh/lmp_ffi.kt"
        bindings.parent.mkdir(parents=True)
        bindings.touch()
        adapters = self.sdk / "kotlin/android"
        adapters.mkdir()
        for name in ("RoomConnection", "Media3RoomPlayer", "OpenSubsonicMedia3", "RoomPlayer", "OpenSubsonicAccount", "StreamingSource"):
            shutil.copy2(smoke.APP / f"src/main/kotlin/{name}.kt", adapters)
        for abi in smoke.ABIS:
            library = self.sdk / "kotlin/jniLibs" / abi / "liblmp_ffi.so"
            library.parent.mkdir(parents=True)
            library.touch()
        # Avoid building an app in each test while still checking the generated APK in build_app.
        gradle = self.root / "gradle"
        gradle.write_text(
            '#!/bin/sh\nset -eu\noutput="$2/build/outputs/apk/debug"\n'
            'mkdir -p "$output"\ncp "$TEST_APK" "$output/listenmesh-android-smoke-debug.apk"\n',
            encoding="utf-8",
        )
        gradle.chmod(0o700)
        self.zipalign = Path(os.environ["ANDROID_HOME"]) / "build-tools" / smoke.BUILD_TOOLS / "zipalign"

    def build(self, *, load_alignment=16384, relro_size=None, zip_alignment=True, compressed=False):
        source = self.root / "fixture.apk"
        with ZipFile(source, "w") as apk:
            for abi, machine in (("x86_64", 62), ("arm64-v8a", 183)):
                apk.writestr(f"lib/{abi}/liblmp_ffi.so", elf(machine, 16384))
                if abi == "arm64-v8a":
                    apk.writestr(f"lib/{abi}/libjnidispatch.so", elf(machine, load_alignment, relro_size),
                                 ZIP_DEFLATED if compressed else ZIP_STORED)
                else:
                    apk.writestr(f"lib/{abi}/libjnidispatch.so", elf(machine, 16384))
        if zip_alignment:
            aligned = self.root / "aligned.apk"
            subprocess.run([self.zipalign, "-P", "16", "4", source, aligned], check=True)
            source = aligned
        env = {**os.environ, "PATH": f"{self.root}{os.pathsep}{os.environ['PATH']}", "TEST_APK": str(source)}
        return smoke.build_app(self.sdk, self.root, self.output, env)

    def test_accepts_a_16_kb_apk(self):
        self.assertTrue(self.build(relro_size=16384).is_file())

    def test_rejects_a_misaligned_elf_segment_even_in_an_aligned_apk(self):
        with self.assertRaisesRegex(ValueError, r"lib/arm64-v8a/libjnidispatch\.so.*LOAD"):
            self.build(load_alignment=4096)

    def test_rejects_writable_data_on_the_trailing_relro_page(self):
        with self.assertRaisesRegex(ValueError, r"lib/arm64-v8a/libjnidispatch\.so.*RELRO"):
            self.build(relro_size=4096)

    def test_rejects_misaligned_native_library_entries_in_the_apk(self):
        with self.assertRaisesRegex(ValueError, "16 KB ZIP alignment"):
            self.build(zip_alignment=False)

    def test_rejects_missing_packaged_connector_even_when_app_sources_exist(self):
        (self.sdk / "kotlin/android/RoomConnection.kt").unlink()
        with self.assertRaisesRegex(FileNotFoundError, "RoomConnection.kt"):
            self.build()

    def test_rejects_compressed_native_library_entries(self):
        with self.assertRaisesRegex(ValueError, "uncompressed"):
            self.build(compressed=True)


if __name__ == "__main__":
    unittest.main()
