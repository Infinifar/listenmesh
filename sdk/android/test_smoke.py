"""Exercise the Android package checks with aligned and misaligned fixtures."""

import os
from pathlib import Path
import struct
import subprocess
from tempfile import TemporaryDirectory
import unittest
from zipfile import ZIP_DEFLATED, ZIP_STORED, ZipFile

import smoke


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

    def test_rejects_compressed_native_library_entries(self):
        with self.assertRaisesRegex(ValueError, "uncompressed"):
            self.build(compressed=True)


if __name__ == "__main__":
    unittest.main()
