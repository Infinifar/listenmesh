# ListenMesh SDK

The Swift and Kotlin SDK exposes typed LMP messages in both directions, the
canonical envelope codec, room-clock estimation, timeline projection and drift
correction. The implementation uses `lmp-core` for the wire format and timing.
Applications supply the network connection, media decoder and audio output.

## Generate bindings

Build the Swift and Kotlin SDK from a ListenMesh source checkout. For the
v0.1.0 release, use the matching source tag.

```sh
git clone --branch v0.1.0 https://github.com/Infinifar/listenmesh.git
cd listenmesh
```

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
| `kotlin/` | Sources in `io.github.infinifar.listenmesh` |

## Consume the SDK

### Swift

Compile the source in `swift/` as the `ListenMesh` module and expose the adjacent
`ListenMeshFFI.modulemap` to Clang. Link the Rust library from `native/`. The
[Swift smoke test](smoke.py) builds the module and links a separate consumer.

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
contents of `kotlin/jniLibs/` into `app/src/main/jniLibs/`. Use the JNA AAR,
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

The [Android player example](android/README.md) turns an accepted room snapshot
into scheduled local playback. Each device signs in to its own music account,
buffers the current and next songs, and reports readiness using the Kotlin SDK.
The example runs in the Android instrumentation test.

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
the Kotlin SDK, the smoke APK, and the emulator and instrumentation logs.
Before installation, the smoke test verifies 16 KB ELF and APK alignment for
both the ListenMesh and JNA libraries. See `apk-alignment.log` in the job artifact.

To run the same check on x86-64 Linux, use Java 17, Gradle 9.6.1, and an
`ANDROID_HOME` with command-line tools 16.0, SDK Platform 36, Build Tools 36.0.0,
platform tools, the emulator, and Google APIs x86_64 system images for API 23 and 35.

```sh
python3 -B sdk/build.py --android
python3 -B sdk/android/smoke.py
```

On an Apple Silicon Mac with Xcode and an iPhone simulator runtime, build the
iOS package and run its application test. When running from the `v0.1.0`
source tag, apply the simulator architecture setting above to the
`ListenMeshSmoke` target in the [smoke project template](ios/smoke/ListenMeshSmoke.xcodeproj/project.pbxproj)
before running the script.

```sh
python3 -B sdk/build.py --ios
python3 -B sdk/smoke.py ios
```

The application consumes the local Swift package and runs the same Swift
checks. The test links an unsigned device build, then builds and launches
the app on a temporary simulator. It verifies the result written by the app
and removes that simulator after the run. The hosted Apple Silicon job passed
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
