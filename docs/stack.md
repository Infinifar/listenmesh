# Technology stack

Pinned choices for the reference implementation, with rationale. Adding a dependency
not listed here requires updating this file; architectural dependencies (async runtime,
transport, storage) require an ADR ([CONTRIBUTING](../CONTRIBUTING.md#adr-process)).

## Toolchain

| Item | Choice |
|---|---|
| Edition | Rust 2024 |
| Development toolchain | pinned in [`rust-toolchain.toml`](../rust-toolchain.toml) |
| MSRV | 1.88 (`workspace.package.rust-version`; driven by `quanta` 0.13 ≥ 1.87 and `proptest` 1.12 ≥ 1.88), checked in CI |
| Safety | `#![forbid(unsafe_code)]` in every crate; `unwrap`/`expect` denied in library code |

## Dependencies allowed in M0

| Crate | Version | Used by | Why |
|---|---|---|---|
| [serde](https://crates.io/crates/serde) | 1.0 | lmp-core | Derive-based (de)serialization of the message types. |
| [postcard](https://crates.io/crates/postcard) | 1.1 | lmp-core | Canonical control-plane encoding: compact varints, positional, `no_std`, a documented [wire format](https://postcard.jamesmunns.com/wire-format) that other languages can implement. |
| [thiserror](https://crates.io/crates/thiserror) | 2.0 | lmp-core, lmp-server, lmp-client | Error types without boilerplate. |
| [quanta](https://crates.io/crates/quanta) | 0.13 | lmp-core | Cheap monotonic timestamps (TSC where available) for probes and the timeline (ADR-0005). |
| [proptest](https://crates.io/crates/proptest) *(dev)* | 1.12 | lmp-core | Property-based codec round-trips and estimator totality. |
| [approx](https://crates.io/crates/approx) *(dev)* | 0.5 | lmp-core | Float assertions in estimator tests. |

No async runtime is used in M0.

## Native QUIC binding (M1)

| Crate | Version | Role |
|---|---|---|
| [quinn](https://docs.rs/quinn/0.11.12/quinn/) | 0.11 | QUIC streams and datagrams with rustls and ring. |
| [bytes](https://docs.rs/bytes/1.12.1/bytes/) | 1.9+ | Shares encoded room broadcasts with Quinn's send buffers. Quinn already uses this crate. |
| [socket2](https://docs.rs/socket2/0.6.5/socket2/) | 0.6 | Requests and reads the kernel UDP receive buffer size when native node operators configure it. Quinn already uses this crate. |
| [tokio](https://docs.rs/tokio/1.54.1/tokio/) | 1.x | Transport tasks, timers and bounded channels. |
| [rcgen](https://docs.rs/rcgen/0.13.2/rcgen/) | 0.13 | Ephemeral LAN demo certificates and test certificates. |
| [getrandom](https://docs.rs/getrandom/0.4.3/getrandom/) | 0.4 | OS randomness for generated client IDs. |

Runtime and transport choices are recorded in
[ADR-0007](adr/0007-quinn-tokio-room-transport.md).

Native servers use a single datagram per Quinn transmit. This bounds the
per-connection packet assembly buffer while carrying control frames and probes.

QUIC membership authentication (M3) uses [subtle](https://docs.rs/subtle/2.6.1/subtle/)
2.6's constant-time equality API for admission and resume credentials.

Planned restart uses postcard for local state, `fs4` 1.1 for a portable
process lock at the workspace MSRV, and `tempfile` 3.27 to replace checkpoints
atomically. Linux uses `rustix` 1.1 to read the cross-process monotonic
timestamp. [ADR-0010](adr/0010-planned-restart-checkpoints.md) · [fs4](https://docs.rs/fs4/1.1.1/fs4/) · [tempfile](https://docs.rs/tempfile/3.27.0/tempfile/) · [rustix](https://docs.rs/rustix/1.1.6/rustix/time/)

Write-behind uses [redb 2.6.4](https://docs.rs/crate/redb/2.6.4) for atomic
room snapshots and revision ceilings at the current MSRV.
[ADR-0011](adr/0011-write-behind-room-storage.md)

Native sharding uses the existing `ring` SHA-256 implementation for stable
placement and `fs4` for shared node leases and exclusive catalog updates.
[ADR-0012](adr/0012-native-room-shards.md)

## Browser transports (M4)

| Crate | Version | Role |
|---|---|---|
| [web-transport-quinn](https://docs.rs/web-transport-quinn/0.11.12/web_transport_quinn/) | 0.11 | HTTP/3 WebTransport sessions above Quinn, with streams, datagrams and session close capsules at the workspace MSRV. |
| [tokio-tungstenite](https://docs.rs/tokio-tungstenite/0.29.0/tokio_tungstenite/) | 0.29 | Binary WebSocket messages and negotiated subprotocol. |
| [tokio-rustls](https://docs.rs/tokio-rustls/0.26.6/tokio_rustls/) | 0.26 | TLS on the TCP listener with the same certificate and ring provider as WebTransport. |
| [futures-util](https://docs.rs/futures-util/) | 0.3 | Separate WebSocket read and write halves. |

The browser example uses Web Audio for local files and the browser's media
decoder, Fetch and a service worker for [remote tracks](opensubsonic.md).
The Android sample uses platform MediaPlayer and MediaDataSource.
The transport decision is recorded in [ADR-0013](adr/0013-browser-transport.md).

## Conformance tooling (M4)

The test-only dependencies `serde_json` 1 and `syn` 2 generate the vector
descriptions and ordered layout from the Rust wire types. `quote` 1 and the
existing `ring` SHA-256 implementation fingerprint canonical validation code.
A standard-library Python codec uses the generated fixtures independently.
The interoperability runner uses the workspace's existing Tokio and QUIC stack.

## Swift and Kotlin SDK (M4)

`lmp-ffi` uses [UniFFI 0.32.2](https://mozilla.github.io/uniffi-rs/0.32/) for
the typed native boundary and binding generation. Kotlin loads its native
library through [JNA 5.18.1](https://central.sonatype.com/artifact/net.java.dev.jna/jna/5.18.1).
The `lmp-core` crate owns the wire types, codec and timing algorithms.
The [room SDK](../sdk/room-client.md) reuses `lmp-client` with its default
QUIC feature disabled. The app supplies WebSocket I/O and playback through
callbacks. This keeps the native QUIC runtime out of standalone SDK builds.
The Android connector uses [OkHttp 4.12.0](https://square.github.io/okhttp/).
The optional ExoPlayer adapter uses [AndroidX Media3 1.11.2](https://developer.android.com/jetpack/androidx/releases/media3).
The iOS package uses Foundation URLSession and AVFoundation.
[ADR-0014](adr/0014-uniffi-sdk.md) and [ADR-0015](adr/0015-room-adapters.md)

## Local WAV playback (M1)

| Crate | Version | Role |
|---|---|---|
| [cpal](https://docs.rs/cpal/0.18.2/cpal/) | 0.18 | Output stream and device timing. Uses ALSA on Linux, Core Audio on macOS and WASAPI on Windows. The optional CLI feature `pipewire-audio` enables native PipeWire and RTKit scheduling on Linux. |
| [hound](https://docs.rs/hound/3.5.1/hound/) | 3.5 | PCM WAV parsing. |
| [ring](https://docs.rs/ring/0.17.14/ring/digest/) | 0.17 | SHA-256 for matching local copies. Already used through the QUIC TLS stack. |
| [rubato](https://docs.rs/rubato/5.1.0/rubato/) | 5.1 | Asynchronous sinc resampling with bounded ratio changes. |
| [audioadapter-buffers](https://docs.rs/audioadapter-buffers/5.2.0/audioadapter_buffers/) | 5.2 | Adapts preallocated sample buffers to the resampler. |
| [triple_buffer](https://docs.rs/triple_buffer/9.0.1/triple_buffer/) | 9.0 | Publishes the latest playback schedule and device measurement across threads. |

The media path is recorded in [ADR-0008](adr/0008-local-wav-playback.md).

## Local decoding and media-clock diagnostics (M2)

| Crate | Version | Role |
|---|---|---|
| [metrics](https://docs.rs/metrics/0.24.6/metrics/) | 0.24 | Room-level signed and absolute drift histograms. |
| [metrics-exporter-prometheus](https://docs.rs/metrics-exporter-prometheus/0.18.3/metrics_exporter_prometheus/) | 0.18 | Optional HTTP scrape endpoint for the demo server. |
| [symphonia](https://docs.rs/symphonia/0.6.1/symphonia/) | 0.6 | Local FLAC and MP3 decoding into interleaved PCM. |

## Planned (later milestones; not yet dependencies)

| Crate | Version at study | Milestone | Role |
|---|---|---|---|
| [iroh](https://crates.io/crates/iroh) | 1.4.1 (2026-10) | M1+ | QUIC with hole punching, relays and content addressing — the foundation for P2P rooms without building a STUN/TURN ecosystem. |
| [rkyv](https://crates.io/crates/rkyv) | — | later | Zero-copy decoding on hot paths (relay profile) if profiling justifies it; postcard stays the canonical encoding. |
| [opus](https://crates.io/crates/opus) | — | M2+ | Encoded chunks for the `control+relay` profile. |
| [tracing](https://crates.io/crates/tracing) | — | M3+ | Structured logs for operations such as reconnect and authority changes. |

## Reference only (read, do not depend)

| Project | Why |
|---|---|
| [ntpd-rs](https://github.com/pendulum-project/ntpd-rs) v1.9.0 | Clock filtering and steering in production Rust; informs `clock-sync.md`. |
| [Snapcast](https://github.com/snapcast/snapcast) | Time-stamped chunk scheduling for the relay profile. |
