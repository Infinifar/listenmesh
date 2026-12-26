# ListenMesh

**ListenMesh Protocol (LMP)** is an open protocol and SDK for listening together
over a LAN or the internet. A shared room server synchronizes track selection,
playback state, and playback position across devices.

## Media sources

Each client gets its audio from a local file or streams it from its music
server. The room identifies the selected track using
[track references](docs/adr/0003-opaque-content-references.md).

The [native CLI](crates/lmp-cli/README.md) plays local WAV, FLAC and MP3 files.
The [browser demo](web/README.md) supports both local files and streaming
and connects to the room over WebTransport or WebSocket.

The browser demo and [Android player example](sdk/android/README.md) can
stream from [OpenSubsonic and Navidrome](docs/opensubsonic.md). Each device
uses its own account on the same music server to load the current track and
prepare the next one. Only a library alias and song ID identify the track in
the room. Audio and music server credentials stay out of the room.

## Run the CLI

Download the Linux or Windows x86-64 archive from the
[ListenMesh v0.1.3 release](https://github.com/Infinifar/listenmesh/releases/tag/v0.1.3)
and extract it. The release includes
[`SHA256SUMS`](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/SHA256SUMS)
for checking the downloads. To start or join a room, follow the
[CLI guide](crates/lmp-cli/README.md) and substitute the path to the extracted
`lmp` or `lmp.exe` for `./target/debug/lmp` in the examples.

## Integrate ListenMesh

The [RoomClient guide](sdk/room-client.md) covers the 0.1.3 SDK
for Kotlin and Swift. Use [Media3 ExoPlayer](sdk/android/media3.md),
[Android MediaPlayer](sdk/android/README.md) or [AVPlayer](sdk/ios/adapters.md)
with a managed WebSocket connection. Other players implement `PlayerAdapter`.
The SDK handles membership, clock sync, readiness, scheduling, drift correction
and reconnection. [Share a room link](sdk/room-client.md#share-a-room) using
locally configured service and music library aliases.

- **Rust** — Install [`lmp-core` 0.1.3](https://crates.io/crates/lmp-core/0.1.3)
  with `cargo add lmp-core@0.1.3`. The [Rust guide](crates/lmp-core/README.md)
  covers the wire codec, clocks, timeline projection and drift correction.
- **Music apps** — See the [OpenSubsonic adapter](web/opensubsonic.mjs),
  [Rust track mapping](docs/opensubsonic.md#rust-room-integration) and
  [two-user Navidrome walkthrough](docs/opensubsonic.md#try-it-with-navidrome).
- **Android** — [Download the AAR](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/listenmesh-sdk-android-0.1.3.aar)
  and [configure Gradle](sdk/README.md#android-aar) for Kotlin, Media3 and
  MediaPlayer on ARM64 and x86-64.
- **iOS** — [Download the Swift package](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/listenmesh-sdk-ios-0.1.3.zip)
  and [add it to Xcode](sdk/README.md#ios-swift-package) for AVPlayer on
  ARM64 devices and simulators.
- **Mobile checksums** — Verify the download with
  [SDK-SHA256SUMS](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/SDK-SHA256SUMS).
- **Desktop and custom builds** — [Generate Swift and Kotlin bindings](sdk/README.md#generate-bindings)
  with the pinned Rust toolchain.

See the [protocol draft](docs/protocol.md) for the wire format and the
[roadmap](docs/roadmap.md) for test results and outstanding acceptance work.

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT) at your option.
