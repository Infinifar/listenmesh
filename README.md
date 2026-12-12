# ListenMesh

**ListenMesh Protocol (LMP)** is an open protocol and SDK for listening together
over a LAN or the internet. A shared room server synchronizes track selection,
playback state, and playback position across devices.

## Media sources

Each client gets its audio from a local file or streams it from its music
server. The room identifies the selected track using
[track references](docs/adr/0003-opaque-content-references.md).

The v0.1.0 [native CLI](crates/lmp-cli/README.md) and [browser demo](web/README.md)
use matching local files on each device. The CLI plays WAV, FLAC and MP3 files,
and the browser demo connects over WebTransport or WebSocket.

The current [browser demo](web/README.md) and [Android player example](sdk/android/README.md)
also support [OpenSubsonic and Navidrome](docs/opensubsonic.md). Each device
uses its own account to stream the current track and prepare the next one.
The room shares a library alias and song ID. Audio and credentials stay out
of the room.

## Run the CLI

Download the Linux or Windows x86-64 archive from the
[ListenMesh v0.1.0 release](https://github.com/Infinifar/listenmesh/releases/tag/v0.1.0)
and extract it. The release includes
[`SHA256SUMS`](https://github.com/Infinifar/listenmesh/releases/download/v0.1.0/SHA256SUMS)
for checking the downloads. To start or join a room, follow the
[CLI guide](crates/lmp-cli/README.md) and substitute the path to the extracted
`lmp` or `lmp.exe` for `./target/debug/lmp` in the examples.

## Integrate ListenMesh

- **Rust** — Install [`lmp-core` 0.1.0](https://crates.io/crates/lmp-core/0.1.0)
  with `cargo add lmp-core@0.1.0`. The [Rust guide](crates/lmp-core/README.md)
  covers the wire codec, clocks, timeline projection and drift correction.
- **Music apps** — See the [OpenSubsonic adapter](web/opensubsonic.mjs),
  [Rust track mapping](docs/opensubsonic.md#rust-room-integration) and
  [two-user Navidrome walkthrough](docs/opensubsonic.md#try-it-with-navidrome).
- **Swift and Kotlin** — Build the UniFFI bindings from source and follow the
  [SDK guide](sdk/README.md) for desktop, iOS and Android integration.

See the [protocol draft](docs/protocol.md) for the wire format and the
[roadmap](docs/roadmap.md) for test results and outstanding acceptance work.

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT) at your option.
