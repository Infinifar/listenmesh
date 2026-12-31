# ListenMesh SDK

Start with [RoomClient and PlayerAdapter](room-client.md) to connect a Kotlin
or Swift player to a room over WebSocket. [Android](android/connection.md)
and [iOS](ios/adapters.md) connectors manage the socket and timer. The app
supplies local media access and audio output. The SDK handles room state,
clock estimation, scheduling, readiness and drift correction.

For apps with their own session implementation, the lower-level API exposes
typed LMP messages, the canonical codec, clocks and playback algorithms.

## Install a mobile SDK

The mobile binaries include the room client, the platform adapters and
the Rust library. Only your app needs to be built. Choose one SDK per app.
Remove previously copied bindings, adapters and native libraries before
installing a binary package.

For version pins, see [Maven and remote SwiftPM](../docs/mobile-distribution.md).
These distribution previews require a repository supplied by the publisher.
Use the existing direct downloads below until that repository is available.

| Download for v0.1.3 | Supported targets | Install |
|---|---|---|
| [Android AAR](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/listenmesh-sdk-android-0.1.3.aar) | API 23+, arm64-v8a and x86_64 | [Gradle settings](#android-aar) |
| [iOS Swift package](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/listenmesh-sdk-ios-0.1.3.zip) | iOS 14+, ARM64 device and simulator | [Xcode setup](#ios-swift-package) |

Download [SDK-SHA256SUMS](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/SDK-SHA256SUMS)
into the same folder. Run the matching command to verify the file.

```sh
grep '  listenmesh-sdk-android-[0-9.]*[.]aar$' SDK-SHA256SUMS | shasum -a 256 -c -
grep '  listenmesh-sdk-ios-[0-9.]*[.]zip$' SDK-SHA256SUMS | shasum -a 256 -c -
```

### Android AAR

Copy the verified AAR to `libs/listenmesh.aar` in the **app module**.
A local AAR has no dependency metadata. Merge these settings
into the app's `build.gradle.kts`. Gradle resolves the other libraries
from Google and Maven Central. The tested app uses AGP 9.4.1 and JDK 17.

```kotlin
android {
    compileSdk = 36
    defaultConfig {
        minSdk = 23
        ndk { abiFilters += setOf("arm64-v8a", "x86_64") }
    }
    compileOptions {
        isCoreLibraryDesugaringEnabled = true
    }
}

dependencies {
    implementation(files("libs/listenmesh.aar"))
    implementation("androidx.media3:media3-exoplayer:1.11.2")
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5")
}
```

Higher compile and minimum SDK versions are fine. Keep only supported ABIs
in the app's final filters. Use the Android JNA **AAR** to include
`libjnidispatch.so`. The ListenMesh AAR carries its own R8 consumer rules.
For network playback, include this permission under `<manifest>`.

```xml
<uses-permission android:name="android.permission.INTERNET" />
```

The room API lives in `io.github.infinifar.listenmesh`. The AAR also
includes the `.example` package for [RoomConnection](android/connection.md),
[Media3 ExoPlayer](android/media3.md) and
[MediaPlayer with OpenSubsonic](android/README.md). To confirm native
loading, call this once in the app.

```kotlin
import io.github.infinifar.listenmesh.LocalClock

fun readClockNs(): ULong = LocalClock().use { it.nowNs() }
```

### iOS Swift package

The minimum supported toolchain for the binary SDK is **Xcode 16.4 with
Apple Swift 6.1.2**. CI uses this version to build the stable Swift module
interfaces. The iOS 14 deployment target describes which devices can run
the app. It does not guarantee that older compilers can import the module.

1. Extract the verified iOS ZIP into a dedicated directory.
   Keep `Package.swift` and `ListenMesh.xcframework` together.
2. In Xcode, add the directory as a local Swift package and select the
   **ListenMesh** product for the app target. SwiftPM embeds the dynamic
   framework. The archive already contains the Swift bindings and Rust
   code. Leave the original `ListenMeshFFI.xcframework` out of the app.
3. Set the deployment target to iOS 14 or later. Choose an ARM64 device
   or an ARM64 simulator on Apple Silicon. If the simulator target also
   requests Intel slices, set `EXCLUDED_ARCHS[sdk=iphonesimulator*]` to
   `x86_64` for the app.

```swift
import ListenMesh

func readClockNs() -> UInt64 { LocalClock().nowNs() }
```

See [AVPlayer and WebSocketRoom](ios/adapters.md) for a complete join
example. The app supplies a playable item from its local account or files
and retains the room until the listener leaves.

## Generate bindings

For development or desktop builds, start with the source tag matching the
intended SDK release. `RoomClient` and player adapters require 0.1.3 or later. The same build also provides
the lower-level codec and timing APIs.

Run the generator from the workspace root with Python 3 and the Rust toolchain
pinned in [`rust-toolchain.toml`](../rust-toolchain.toml).

```sh
python3 -B sdk/build.py
```

The default output is `target/listenmesh-sdk`. Use `--out-dir` for a different
dedicated output directory. A successful build replaces the full SDK there,
including any Android libraries from an earlier invocation. Use the generated
sources and native library from the same build. The output includes both project
license texts.

| Directory | Contents |
|---|---|
| `native/` | Rust dynamic library for the build host |
| `swift/` | `ListenMesh.swift`, C header and `ListenMeshFFI.modulemap` |
| `swift/ios/` | With `--ios`, Swift package with the XCFramework, WebSocketRoom and AVRoomPlayer |
| `kotlin/` | Sources in `io.github.infinifar.listenmesh` |
| `kotlin/android/` | With `--android`, OkHttp, MediaPlayer and Media3 adapter sources |

## Consume the SDK

The examples below use the lower-level API. With `RoomClient`, the SDK
already owns probes, application messages and clock estimation.

### Swift

Compile the source in `swift/` as the `ListenMesh` module and expose the adjacent
`ListenMeshFFI.modulemap` to Clang. Link the Rust library from `native/`. The
[Swift smoke test](smoke.py) builds the module and links a separate consumer.
If the iOS package is present, the test compiles the Swift files from that
package. Otherwise it uses the host bindings and the checkout's adapters.
AVRoomPlayer requires AVFoundation and is excluded from Linux builds.

```swift
import ListenMesh

let clock = LocalClock()
let probe = ClientEnvelope(
    version: protocolVersion(), epoch: 0, revision: 0,
    body: .probe(Probe(seq: 1, t0: clock.nowNs()))
)
let bytes = try encodeClientEnvelope(envelope: probe)
```

For an iOS application, generate a Swift package with ARM64 slices for devices
and the simulator. The package sets an iOS 14 deployment target.

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
python3 -B sdk/build.py --ios
```

In Xcode, add `target/listenmesh-sdk/swift/ios` as a local package and add the
`ListenMesh` product to the app target. The package compiles the generated Swift
bindings and links the target slice of `ListenMeshFFI.xcframework` and `libiconv`.
The Swift example above uses the same `ListenMesh` module. For simulator builds,
select an ARM64 simulator destination on an Apple Silicon Mac. If Xcode also
compiles the app for x86_64, set `EXCLUDED_ARCHS[sdk=iphonesimulator*]` to
`x86_64` for the app target. [Apple's binary Swift package guide](https://developer.apple.com/documentation/xcode/distributing-binary-frameworks-as-swift-packages)

### Kotlin

Add the generated sources under `kotlin/io/` to your Kotlin source set and
depend on `net.java.dev.jna:jna:5.18.1`. On a desktop JVM, make the native
library discoverable, for example with `-Djna.library.path` pointed at `native/`.
The smoke test compiles the generated sources into a JAR and then uses that JAR
from a separate consumer.

```kotlin
import io.github.infinifar.listenmesh.*

LocalClock().use { clock ->
    val probe = ClientEnvelope(
        protocolVersion(), 0uL, 0uL,
        ClientMessage.Probe(Probe(1u, clock.nowNs()))
    )
    val bytes = encodeClientEnvelope(probe)
}
```

For Android, install the NDK and `cargo-ndk`, then build the API 23 native
libraries for `arm64-v8a` and `x86_64`. CI uses NDK `28.2.13676358` and checks
16 KB alignment in the APK.

```sh
rustup target add aarch64-linux-android x86_64-linux-android
python3 -B sdk/build.py --android
```

Copy the generated `kotlin/io/` tree into the app's Kotlin source set and the
contents of `kotlin/jniLibs/` into `app/src/main/jniLibs/`. Select the
[connection](android/connection.md) and [player adapter](android/media3.md)
sources you need from `kotlin/android/`. Use the JNA AAR,
set `minSdk` to 23 or higher, and limit the packaged ABIs to those built by the
SDK.
Apps supporting API 23 also need [core library desugaring](https://developer.android.com/studio/write/java8-support#library-desugaring)
because JNA uses Java 8 APIs introduced on Android in API 24. Add these
settings to the app module's `build.gradle.kts`.

```kotlin
android {
    defaultConfig {
        minSdk = 23
        ndk {
            abiFilters += setOf("arm64-v8a", "x86_64")
        }
    }
    compileOptions {
        isCoreLibraryDesugaringEnabled = true
    }
}

dependencies {
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5")
}
```

### Timing and identity

Use one `LocalClock` for both the send and receive timestamps of a probe.
`RoomClockEstimator` consumes matched replies and converts between local and
room-clock nanoseconds. Clear it on reconnect. Pass room time to `positionAt`
to derive the media position in milliseconds. Feed simultaneous measured and
expected positions to `PlaybackDriftController` and call `finishSeek` when a
corrective seek has settled. Release Kotlin native clock and drift objects
with `use` or `close`.

The codec operates on complete envelopes before transport framing. Use
`clientIdFromBytes` to validate the length of a client ID before constructing
messages for a new connection and `clientIdToBytes` to recover its wire bytes.
Client IDs compare by value and can serve as map keys. For Kotlin fingerprint
and extension payloads, use `contentEquals` to compare the byte arrays.
Epochs, revisions, and nanosecond timestamps retain their full unsigned width
in both SDKs.

### Android playback with OpenSubsonic or Navidrome

The [Android player example](android/README.md) implements `PlayerAdapter`
and also supports manually supplied snapshots. Each device signs in to its own music account,
buffers the current and next songs, and reports readiness using the Kotlin SDK.
The example runs in the Android instrumentation test.

## Build mobile packages as a maintainer

Use the [release handoff](../docs/releases.md#publish-mobile-sdks) for
distribution. The following commands reproduce the individual packaging
steps from a checkout with the appropriate platform tools.

**Android** on a Linux build host with the Android SDK and Gradle

```sh
python3 -B sdk/build.py --android
python3 -B sdk/android/package.py
cargo build --locked -p lmp-cli
python3 -B sdk/android/smoke.py --aar target/listenmesh-android-dist/listenmesh.aar \
  --output target/listenmesh-aar-smoke --room-server target/debug/lmp
```

**iOS** on an Apple Silicon Mac with Xcode 16.4 and Python 3.11 or newer

```sh
export DEVELOPER_DIR=/Applications/Xcode_16.4.app/Contents/Developer
python3 -B sdk/build.py --ios
python3 -B sdk/ios/package.py
installed=$(mktemp -d)
mkdir -p "$installed/swift/ios"
unzip -q target/listenmesh-ios-dist/listenmesh-ios.zip -d "$installed/swift/ios"
python3 -B sdk/smoke.py ios --sdk-dir "$installed"
```

## Run the language tests

With Swift on the path, or Kotlin and Java on the path plus the JNA JAR

```sh
python3 -B sdk/smoke.py swift
python3 -B sdk/smoke.py kotlin --jna /path/to/jna-5.18.1.jar
```

Each test compiles a separate consumer, runs the accepted and rejected wire
vectors, and checks clock mapping, timeline projection and the drift controller.
The `linux-sdk` GitLab job runs both host consumers on Linux and uploads the
generated SDK, including the ARM64 iOS Swift package, as a build artifact.

The `android-sdk` GitLab job packages the Kotlin consumer with both Android
libraries and runs it on temporary KVM emulators. It tests x86_64 on Android
API 23 and 35, and arm64-v8a through translation on API 35. The job uploads
the Kotlin SDK, AAR, test APKs and logs. A separate R8-minified consumer
uses only the AAR. MediaPlayer and ExoPlayer join one WSS room and stream
from a [shared test library](../docs/navidrome-fixture.md) with separate
accounts. Both must play before the server sends the last 512 KiB. They
seek, pause, play repeated entries and exchange roles for a late join.
Before installation, the smoke test verifies 16 KB ELF and APK alignment for
both the ListenMesh and JNA libraries. See `apk-alignment.log` in the job artifact.

To run the same check on x86-64 Linux, use Java 17, Gradle 9.6.1, and an
`ANDROID_HOME` with command-line tools 16.0, SDK Platform 36, Build Tools 36.0.0,
platform tools, the emulator, and Google APIs x86_64 system images for API 23 and 35.
The paired check also uses OpenSSL and two concurrent emulators. Building
the CLI requires pkg-config and ALSA development files (`alsa-lib-devel`
on Rocky or `libasound2-dev` on Debian). The check forwards
a loopback-only room over ADB and compares the paused decoder positions
after a shared seek. The threshold of 250 ms tests control interoperability.
It does not measure acoustic skew. Run one paired suite per runner at a
time. When multiple ADB servers discover the same API 23 emulator, port
forwarding can fail with `more than one device/emulator`. See the matching
`pair-emulator-*.log` for that device's output.

```sh
python3 -B sdk/build.py --android
cargo build --locked -p lmp-cli
python3 -B sdk/android/smoke.py --room-server target/debug/lmp
```

On an Apple Silicon Mac with Xcode and an iPhone simulator runtime, build the
iOS package and run its application test.

```sh
python3 -B sdk/build.py --ios
python3 -B sdk/smoke.py ios
```

The application consumes the local Swift package and runs the same Swift
checks plus [AVPlayer recovery, natural end and replay](ios/adapters.md#recover-a-failed-track).
The test links an unsigned device build, then builds and launches
the app on a temporary simulator. It verifies the result written by the app
and removes that simulator after the run. For the binary package, CI also
tests the oldest available iPhone runtime at or above iOS 14 when it is
older than the SDK-matched runtime. The job logs each runtime. An iOS 14
run requires a compatible host with that runtime installed.

The hosted Apple Silicon job passed
this check on iOS 18.5 at `fc7b9c5`. [Hosted iOS test](https://github.com/Infinifar/listenmesh/actions/runs/47307716013/job/144954869237)

To run the same test on a physical iPhone, prepare a project in a new directory.

```sh
python3 -B sdk/smoke.py ios --prepare-only target/listenmesh-ios-smoke
```

Open `target/listenmesh-ios-smoke/ListenMeshSmoke.xcodeproj` on the Mac. Select
your signing team and the phone in Xcode, then run the app. The app displays
the result and saves it as `Documents/listenmesh-sdk-smoke.txt`. The prepared
project includes the SDK and fixture files and can be copied from a Linux host
that built the iOS package.
