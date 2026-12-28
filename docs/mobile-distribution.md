# Versioned Android and iOS dependencies

Use the verified [mobile release staging directory](../CONTRIBUTING.md#publish-mobile-sdks)
to prepare a Maven repository and a standalone Swift package. This adds two
installation options alongside the [local SDK downloads](../sdk/README.md#install-a-mobile-sdk).
The preparation command works offline and never uploads an asset, creates a
tag or changes the input directory.

## Prepare a release

Use Python 3.11 or later and the same clean tooling checkout that ran
`stage_mobile_sdk.py`. The release tag must resolve locally. Set `tag`
to that tag, including its `v` prefix, and use a new output directory.

```sh
python3 -B tools/prepare_mobile_distribution.py target/mobile-release \
  target/mobile-dependencies "${tag:?Set the tested SDK tag}"
(cd target/mobile-dependencies/release && shasum -a 256 -c SDK-DISTRIBUTION-SHA256SUMS)
```

The command verifies the source commit against the tag, the packaging
commit against the checkout, the crate version, both package hashes,
the original receipt and the archive contents. Use the staging directory
produced by trusted CI jobs. Checksums detect accidental damage and
mismatched files but cannot authenticate a rewritten receipt.

For version `X.Y.Z`, the output directory contains the following files.

| Path | Purpose |
|---|---|
| `maven/io/github/infinifar/listenmesh-android/X.Y.Z/` | AAR, POM and per-file SHA-256 sidecars |
| `swiftpm/` | Standalone package manifest and license texts |
| `release/listenmesh-sdk-android-X.Y.Z-maven.zip` | Same Maven tree, rooted at `io/` |
| `release/listenmesh-sdk-ios-X.Y.Z.xcframework.zip` | SwiftPM binary target with a single root `ListenMesh.xcframework` |
| `release/listenmesh-sdk-ios-X.Y.Z-swiftpm.zip` | Copy of the standalone package at the archive root |
| `release/SDK-DISTRIBUTION.json` | Tag, source and tooling revisions, original and derived hashes, Maven coordinate |
| `release/SDK-DISTRIBUTION-SHA256SUMS` | Hashes of the three new ZIPs and distribution record |

### Publish in order

1. Keep the original direct downloads and their checksum manifest. Attach
   the new `release/` files to the matching GitHub release. Check that the
   XCFramework ZIP is accessible at the exact HTTPS URL in `swiftpm/Package.swift`.
   Verify its downloaded bytes with `swift package compute-checksum` and
   compare the result with the generated manifest.
2. Serve the `maven/` directory from a trusted Maven repository. Copy the
   new version subtree and keep existing versions intact. The portable
   Maven ZIP can be extracted at the repository root. Use a static HTTPS
   endpoint or a file repository for validation. No repository URL or
   Maven Central publication is implied.
3. Commit the contents of `swiftpm/` at the root of a separate Git
   repository and tag that commit `X.Y.Z`. Give the tag the same numeric
   version as the release. The checksum depends on the finished binary, so
   the package repository can be tagged after the SDK source tag is fixed.
4. Verify both installations from empty consumer projects. Test upgrading
   and rolling back with explicit version pins. Preserve the existing tags
   and asset bytes when distributing a fix under a new version.

## Android consumer

Use the repository root from the publisher in `settings.gradle.kts`.
The example reserves the SDK group for that repository.

```kotlin
dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
        exclusiveContent {
            forRepository {
                maven { url = uri("https://packages.example.org/listenmesh/maven/") }
            }
            filter { includeGroup("io.github.infinifar") }
        }
    }
}
```

In the app module, replace `X.Y.Z` with a published version.

```kotlin
dependencies {
    implementation("io.github.infinifar:listenmesh-android:X.Y.Z")
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5")
}
```

Keep the [Android compile options and ABI filters](../sdk/README.md#android-aar),
including `isCoreLibraryDesugaringEnabled = true`. Remove the file-based
ListenMesh AAR. Use the coordinate without an `@aar` suffix so Gradle reads
the POM. Its Media3, OkHttp and JNA dependencies come from the
[library build](../sdk/android/library/build.gradle.kts). JNA uses its AAR
artifact to provide `libjnidispatch.so`. R8 rules live in the SDK AAR.
Verify the final minified client on both supported ABIs.

## Swift consumer

Add the standalone package repository to Xcode and select an exact
release version. Link the **ListenMesh** product. For a SwiftPM app,
use the publisher's Git URL and a version pin in the package dependency.

```swift
.package(url: "https://packages.example.org/listenmesh-swift.git", exact: "X.Y.Z")
```

SwiftPM verifies the downloaded framework ZIP against the checksum in
`Package.swift`. Keep the [Xcode and platform requirements](../sdk/README.md#ios-swift-package).
The binary includes both ARM64 slices and the Rust library. Remove any
previous local copy before adding the remote dependency.

## CI previews

To test one platform before both release jobs finish, pass one archive
and the numeric version without a `v` prefix. Use a separate output path
per invocation.

```sh
python3 -B tools/prepare_mobile_distribution.py --preview android \
  target/listenmesh-android-dist/listenmesh.aar target/android-preview "${tag#v}"
python3 -B tools/prepare_mobile_distribution.py --preview ios \
  target/listenmesh-ios-dist/listenmesh-ios.zip target/ios-preview "${tag#v}"
python3 -B tools/test_prepare_mobile_distribution.py
```

A preview validates one package's structure. It skips the cross-platform
provenance and tag checks and omits the distribution receipt and checksum
manifest. Use the full release preparation step before publication.

## Version upgrade rehearsals

Use [the standalone Gradle consumer](../sdk/android/maven-consumer/README.md)
with the verified v0.1.3 AAR and a freshly built candidate. Cache the
originals on GitLab SDK runners under `$HOME/.cache/listenmesh/` as
`listenmesh-sdk-android-0.1.3.aar` and `listenmesh-sdk-ios-0.1.3.zip`,
or set `LISTENMESH_BASELINE_AAR` and `LISTENMESH_BASELINE_IOS` to the
absolute paths of the two downloads. Both jobs pin the originals' SHA-256.
The Linux SDK job runs the baseline HTTPS check below. The Android job
runs the Maven upgrade test for branch builds and preserves its logs.

For iOS, start with the [direct v0.1.3 SDK](../sdk/README.md#install-a-mobile-sdk).
On an Apple Silicon Mac with Xcode 16.4 and a simulator runtime, run the
following after building the candidate and the host CLI.

```sh
python3 -B sdk/ios/version_smoke.py listenmesh-sdk-ios-0.1.3.zip \
  target/listenmesh-ios-dist/listenmesh-ios.zip --room-server target/debug/lmp
```

The harness builds an app outside the checkout, resolves exact Git versions
from a temporary local mirror and checks the embedded framework version.
The mirror replaces the generated manifest's verified URL and checksum
with a path to the same extracted binary. Xcode tests the framework and
version selection here. The HTTPS transfer is tested separately on Linux.
It installs the original, the candidate and the original again on one
disposable simulator. It checks live WSS join, playback, socket loss and
recovery against the same server after each install. Only the simulator
trusts the temporary room certificate. Production installation requires
neither the test server nor the build toolchain for the SDK itself.

Test the HTTPS distribution separately on a Linux machine with Swift,
OpenSSL 3 and unprivileged bubblewrap. The test serves the generated ZIP
on loopback, substitutes that origin in the preview manifest and limits
the test CA to the resolver's namespace. It checks the Git tag, the actual
download and checksum, and rejection of a wrong checksum or untrusted TLS
certificate. Before publishing, run the same check against the exact ZIP
from the successful candidate iOS job. Use the version recorded in that
job's `provenance.json`. The disposable Git tags and loopback HTTP server
exercise the package before any public hosting is needed.

```sh
python3 -B tools/test_swiftpm_https.py listenmesh-sdk-ios-0.1.3.zip 0.1.3
python3 -B tools/test_swiftpm_https.py target/listenmesh-ios-dist/listenmesh-ios.zip 0.1.4
```
