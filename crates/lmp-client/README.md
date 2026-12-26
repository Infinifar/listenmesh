# lmp-client

Part of the [ListenMesh Protocol (LMP)](https://github.com/Infinifar/listenmesh) workspace.

The client library handles room snapshots, resync, clock probing, local
timeline scheduling and group seek readiness. The default `quic` feature
includes the native QUIC transport.

For an app-owned binary WebSocket, use `web::WebSession` with
`default-features = false`. Feed complete messages to `receive`, send frames
returned by `start` and `poll`, and use the same monotonic clock for both
directions. The [higher-level room SDK](../../sdk/room-client.md) adds a
connection lifecycle and player adapter for Kotlin and Swift.

Licensed under either of MIT or Apache-2.0 at your option.
