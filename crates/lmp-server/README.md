# lmp-server

Part of the [ListenMesh Protocol (LMP)](https://github.com/Infinifar/listenmesh) workspace.

The room actor processes messages through a bounded inbox and publishes encoded
updates to bounded connection outboxes. It serves a single control-only room
over QUIC and coordinates group seeks with a bounded readiness wait. See the
[roadmap](../../docs/roadmap.md) for the remaining M1 work.

Licensed under either of MIT or Apache-2.0 at your option.
