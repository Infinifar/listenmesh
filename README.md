# ListenMesh

**ListenMesh Protocol (LMP)** — an open, media-source-agnostic protocol for synchronized group listening.

The [native CLI](crates/lmp-cli/README.md) runs persistent QUIC rooms and plays
matching local WAV, FLAC and MP3 files. The [browser demo](web/README.md)
synchronizes matching local files using WebTransport or WebSocket. The
two-machine audio acceptance tests are pending.

The [Swift and Kotlin SDK](sdk/README.md) exposes the protocol codec, room
clock and playback algorithms to native applications.

See the [protocol draft](docs/protocol.md) and [roadmap](docs/roadmap.md).

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
