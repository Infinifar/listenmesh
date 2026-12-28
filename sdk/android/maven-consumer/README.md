# A standalone Android Maven consumer

This instrumentation-only app uses the SDK's public v0.1.3 interfaces.
Its Gradle build declares the ListenMesh coordinate and core library
desugaring. The Maven POM supplies Media3, OkHttp and the JNA AAR. The
[runner](../maven_smoke.py) copies this project into a temporary directory,
adds a silent PCM fixture and a temporary public TLS certificate, and builds
two minified APKs. The private key stays outside the app.

Run from the repository root with the Android SDK, Gradle and JDK used by
the [Android verification job](../../../.gitlab-ci.yml). The full check also
uses OpenSSL, KVM and the API 35 Google APIs x86-64 image. Run it separately
from other emulator jobs on the same host.

```sh
python3.11 -B sdk/android/test_maven_smoke.py
python3.11 -B sdk/android/maven_smoke.py \
  --baseline /path/to/listenmesh-sdk-android-0.1.3.aar \
  --candidate target/listenmesh-android-dist/listenmesh.aar \
  --version 0.1.4 --room-server target/debug/lmp
```

The runner checks the original [v0.1.3 AAR](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/listenmesh-sdk-android-0.1.3.aar)
against its pinned SHA-256. It creates a temporary Maven repository from
the two [distribution previews](../../../docs/mobile-distribution.md#ci-previews).
The baseline POM uses the dependencies from the original AAR's packaging
commit. The candidate POM uses the dependencies in the current Android
library build, so a dependency update affects only the candidate APK.
The preview version only selects a local Maven coordinate. This check
does not publish a package or claim release provenance for the previews.

With cached Gradle dependencies add `--offline`. Replace
`--room-server target/debug/lmp` with `--build-only` to check both APKs,
native libraries and 16 KiB alignment without starting ADB. Both builds
use the same signing identity, application ID and version code.

The full run serves one WSS room called `demo` and uses `adb install -r`
for the original APK, the preview APK and the original APK again. The app
keeps its preferences through both replacements. The first install suggests
`song-42`. Later installs use new memberships and must recover the same
track and paused position from the server. Each install plays through
ExoPlayer, drops incoming bytes on the active socket and waits for the SDK
to detect the silent connection and close it. A fresh socket must restore
the same membership and playback must progress before pausing. The runner writes
per-install results in `target/listenmesh-maven-smoke/` and cleans up the
port forwarding and app on exit.

Add `--baseline-room-server /path/to/released/lmp` to repeat the sequence
using an older server. Verify that binary against its release checksums.
Both runs reuse the APKs, and each starts with a separate room store and
a clean app install.
