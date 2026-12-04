# ListenMesh

**ListenMesh Protocol (LMP)** — an open, media-source-agnostic protocol for synchronized group listening.

The [native CLI](crates/lmp-cli/README.md) runs persistent QUIC rooms and plays
matching local WAV, FLAC and MP3 files. The [browser demo](web/README.md)
synchronizes matching local files using WebTransport or WebSocket.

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
- **Swift and Kotlin** — Build the UniFFI bindings from source and follow the
  [SDK guide](sdk/README.md) for desktop, iOS and Android integration.

See the [protocol draft](docs/protocol.md) for the wire format and the
[roadmap](docs/roadmap.md) for test results and outstanding acceptance work.

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT) at your option.
