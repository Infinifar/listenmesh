"""Validate the mobile release archives without extracting or running them."""

from io import BytesIO
from pathlib import Path
import plistlib
import stat
from xml.parsers.expat import ExpatError
from zipfile import BadZipFile, ZipFile
from zlib import error as ZlibError


SWIFT_MANIFEST = Path(__file__).resolve().parents[1] / "sdk/ios/binary/Package.swift"
FRAMEWORK = "ListenMesh.xcframework"
LICENSES = {"LICENSE-APACHE", "LICENSE-MIT"}


def archive_files(bundle):
    """Return regular files only, allowing the directory records used by Gradle."""
    files = set()
    seen = set()
    for member in bundle.infolist():
        name = member.filename.removesuffix("/")
        key = name.casefold()
        expected = stat.S_IFDIR if member.is_dir() else stat.S_IFREG
        if (member.orig_filename != member.filename or key in seen or ":" in name or "\\" in name
                or any(part in ("", ".", "..") for part in name.split("/"))
                or stat.S_IFMT(member.external_attr >> 16) not in (0, expected)
                or (member.is_dir() and member.file_size)
                or (not member.is_dir() and member.external_attr & 0x10)):
            raise ValueError(f"Unsafe or duplicate mobile SDK entry: {member.filename!r}")
        seen.add(key)
        if not member.is_dir():
            files.add(name)
    corrupt = bundle.testzip()
    if corrupt is not None:
        raise ValueError(f"Bad CRC in mobile SDK entry: {corrupt}")
    return files


def check_files(bundle, required, optional):
    files = archive_files(bundle)
    extra = files - required - optional
    if extra:
        raise ValueError(f"Unexpected mobile SDK file: {min(extra)}")
    for name in sorted(required):
        if name not in files or not bundle.getinfo(name).file_size:
            raise ValueError(f"Missing or empty mobile SDK file: {name}")


def verify_android(bundle):
    check_files(bundle, {"AndroidManifest.xml", "classes.jar", "proguard.txt",
                         "jni/arm64-v8a/liblmp_ffi.so", "jni/x86_64/liblmp_ffi.so"},
                {"R.txt", "META-INF/com/android/build/gradle/aar-metadata.properties"})
    with ZipFile(BytesIO(bundle.read("classes.jar"))) as jar:
        files = archive_files(jar)
        package = "io/github/infinifar/listenmesh/"
        if not {package + "RoomClient.class", package + "PlayerAdapter.class"} <= files:
            raise ValueError("Missing SDK classes in classes.jar")
        for name in files:
            if (name.startswith(package) and name.endswith(".class")
                    or name.startswith("META-INF/") and name.endswith(".kotlin_module")
                    or name in {f"META-INF/listenmesh/{license}" for license in LICENSES}):
                continue
            raise ValueError(f"Unexpected classes.jar file: {name}")


def plist(bundle, name):
    info = plistlib.loads(bundle.read(name))
    if not isinstance(info, dict):
        raise ValueError(f"Invalid property list in {name}")
    return info


def verify_ios(bundle, version):
    required = {"Package.swift", f"{FRAMEWORK}/Info.plist", *LICENSES}
    optional = set()
    platforms = {"ios-arm64": "iPhoneOS", "ios-arm64-simulator": "iPhoneSimulator"}
    for identifier, platform in platforms.items():
        base = f"{FRAMEWORK}/{identifier}/ListenMesh.framework"
        modules = f"{base}/Modules/ListenMesh.swiftmodule"
        stem = "arm64-apple-ios" + ("-simulator" if platform == "iPhoneSimulator" else "")
        required.update((f"{base}/ListenMesh", f"{base}/Info.plist", f"{base}/Headers/ListenMesh.h",
                         f"{base}/Modules/module.modulemap", f"{modules}/{stem}.swiftinterface"))
        optional.update(f"{modules}/{stem}.{suffix}" for suffix in ("abi.json", "private.swiftinterface", "swiftdoc"))
        optional.add(f"{modules}/Project/{stem}.swiftsourceinfo")
    check_files(bundle, required, optional)
    if bundle.read("Package.swift") != SWIFT_MANIFEST.read_bytes():
        raise ValueError("Package.swift does not match the binary package template")

    info = plist(bundle, f"{FRAMEWORK}/Info.plist")
    libraries = info.get("AvailableLibraries")
    if (info.get("CFBundlePackageType") != "XFWK" or not isinstance(libraries, list)
            or len(libraries) != len(platforms) or not all(isinstance(lib, dict) for lib in libraries)
            or {lib.get("LibraryIdentifier") for lib in libraries} != platforms.keys()):
        raise ValueError("Expected ARM64 device and simulator slices in the XCFramework")
    for lib in libraries:
        identifier = lib["LibraryIdentifier"]
        platform = platforms[identifier]
        if (lib.get("LibraryPath") != "ListenMesh.framework"
                or lib.get("BinaryPath") != "ListenMesh.framework/ListenMesh"
                or lib.get("SupportedArchitectures") != ["arm64"] or lib.get("SupportedPlatform") != "ios"
                or lib.get("SupportedPlatformVariant") != ("simulator" if platform == "iPhoneSimulator" else None)):
            raise ValueError(f"Unexpected library description for {identifier}")
        metadata = plist(bundle, f"{FRAMEWORK}/{identifier}/ListenMesh.framework/Info.plist")
        if (metadata.get("CFBundlePackageType") != "FMWK" or metadata.get("CFBundleExecutable") != "ListenMesh"
                or metadata.get("CFBundleSupportedPlatforms") != [platform]
                or metadata.get("CFBundleShortVersionString") != version):
            raise ValueError(f"Expected a {platform} ListenMesh framework at version {version}")


def verify_contents(path, platform, version):
    try:
        with ZipFile(path) as bundle:
            if platform == "ios":
                verify_ios(bundle, version)
            elif platform == "android":
                verify_android(bundle)
            else:
                raise ValueError(f"Unknown SDK platform: {platform}")
    except (BadZipFile, ZlibError, RuntimeError, plistlib.InvalidFileException, ExpatError, TypeError) as error:
        raise ValueError(f"Invalid {platform} SDK archive: {error}") from error
