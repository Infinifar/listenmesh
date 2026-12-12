# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
The **protocol** is versioned separately via the envelope `ver` field; see
[`docs/protocol.md` §9](docs/protocol.md#9-versioning-and-evolution).

## [Unreleased]

### Added

- Progressive OpenSubsonic playback in the browser, with byte-range seeks,
  prefetching of the next entry and host-driven advancement on natural end.
- A [Kotlin Android player example](sdk/android/README.md) with streaming
  MediaDataSource, scheduled playback and next-track preparation.

- The browser demo can load a shared OpenSubsonic song ID from Navidrome
  or another compatible server. Each device uses its own API key. See the
  [integration examples](docs/opensubsonic.md).
- Browser controls for skipping and changing playback speed. Native audio
  follows the room rate through resampling.

- Cargo workspace with `lmp-core`, `lmp-server`, `lmp-client`, `lmp-conformance`
  and `lmp-cli`; pinned toolchain, shared lints, rustfmt and clippy configuration.
- CI: `fmt --check`, `clippy -D warnings`, tests on Linux/macOS/Windows,
  `rustdoc -D warnings`, MSRV check.
- GitLab builds Windows x64 test bundles on Rocky and can run the bundles on
  a tagged native Windows runner. The native job exercises crash recovery and
  shard migration using the verified release ZIP.
- GitLab packages `lmp-core` and verifies the standalone crate and its registry
  consumer before archiving the release candidate.
- GitLab builds Linux and Windows x86-64 CLI release archives with source
  revisions and SHA-256 checksums.
- GitLab assembles the checked CLI and crate archives from the same commit
  into one release candidate with a verified Windows test receipt.
- A release staging command checks the GitLab candidate against the GitHub
  tag and copies the verified assets into an upload directory.
- Community files: contributing guide (incl. ADR process), code of conduct,
  security policy, issue and pull request templates.
- `lmp-core`: core message set (`Envelope`, client/server messages, `Content`,
  `Snapshot`, …) with canonical postcard codec, strict decoding (version check,
  trailing bytes, extension-name validation), property-based round-trip tests and
  byte-exact golden vectors (`crates/lmp-conformance/vectors/v0.hex`).
- `lmp-core`: `MonotonicClock` (quanta) and `ClockEstimator` — NTP four-timestamp
  sampling, lowest-RTT-third filtering, centered least-squares regression for
  offset and skew (ppm); deterministic synthetic-network tests asserting skew
  error < 5 ppm.
- Draft v0 protocol specification, six proposed ADRs, and a roadmap for the
  two-client playback demonstration.
- `lmp-core`: derive media position from a timeline and room-clock time with
  fixed-point rate scaling and saturation.
- `lmp-client`: adaptive clock probing and local activation of scheduled
  timelines, exercised together in a two-client play and pause simulation.
- `lmp-core`: playback drift controller with bounded rate correction,
  consecutive-strike seek decisions and an explicit post-seek settling gate.
- `lmp-server` and `lmp-client`: in-memory single-room sessions with bounded
  queues, full late-join snapshots, scheduled play and pause, and resync after
  missed or invalid state updates.
- Native QUIC transport with a framed control stream and independent clock
  datagrams, plus a `serve`/`join` CLI demo for inspecting a room playhead.
- Group seeks with a suspended snapshot, revision-aware buffering reports, a
  shared resume time, and a timeout for slow members. The CLI can exercise this
  flow with simulated buffering.
- Admission budgets per validated source and member identity, reliable control
  pacing, and a minimum deputy tenure preserved through reconnect and restart.
- Per-room drift medians over recent distinct responders and a PipeWire
  playback check for host loss, link interruption and planned restart.
- Persistent room snapshots in redb with a configurable crash-loss revision
  bound and restart recovery that preserves the client's revision floor.
- Native multi-room nodes, consistent-hash placement, offline shard migration,
  and automatic CLI reconnection through an updated routing table.
- Sharded nodes can request a UDP receive buffer and report the installed size.
- On Linux a node can read several UDP receive queues through one QUIC endpoint.
- Native audio clients can request a playback callback buffer duration.
- `serve-web` with WebTransport and WebSocket on a persistent browser room,
  transport-aware clock weighting, and a browser demo for matching local audio.
- Language-neutral wire vectors with rejection cases, a standalone Python codec,
  and an interoperability runner for external QUIC server and client processes.
- Single-node QUIC capacity runner with real client sessions, per-intent
  measurements across the room, and a verifier for distributed samples.
- Typed UniFFI SDK for Swift and Kotlin with the LMP envelope codec, clocks,
  timeline projection and drift correction.

### Changed

- `serve` and `serve-web` share validation for node-only flags and use the same
  startup and shutdown code for persistent rooms.
- The loopback capacity coordinator can admit generators in groups with a
  configured maximum number filling at once.
- Native QUIC now negotiates `lmp/0.1`. Padded probe requests cap reply size.
  Upgrade the client and server together.
- Queued room checkpoints share immediate redb transactions under load.
- Clients can opt into compact admission notifications for established room members.
- Capacity runs can cap parallel room fills and surface disconnected clients
  while a room is still admitting its members.
- Distributed capacity runs schedule intents by global room number and can
  verify each slot when pooling results from separate generators.
- Capacity generators reuse the global room slots to spread disconnects after
  the common liveness window.
- Distributed generators can wait for a coordinated start after admission.
  Their sample files identify the run for verification.
- The loopback coordinator accepts explicit CPU counts for each generator
  and records the assigned CPUs in the live plan.
- The loopback coordinator accepts mixed room occupancy, verifies the planned
  membership of each room, and reports latency by room size.
- Capacity generators can bind QUIC endpoints to explicitly configured local
  source addresses for runs across multiple hosts.
- The recorded audio chaos test checks for dropouts between markers and verifies
  the playback alignment deadline after each failure.
- The native audio client reports cumulative applied slew extrema. The M2 checker
  verifies those extrema, canary histograms and paired recording markers.
- The native audio client's exit summary reports playback callback timing and
  CPAL underrun notifications.
- M2 capture checks can verify a full continuity window from a fixture with a
  continuous reference tone.
- Established native clients cap adaptive clock probing at 2 Hz during recent
  jitter or repeated losses.
- Native and browser peers use separately sized tasks. Clock estimation ranks
  indices into the observation window to reduce per-session heap use.
- Clock estimation stores transport tags separately and ranks the retained
  samples using stack workspace for default-sized windows.
- Native clients receive control frames in the session driver and resume
  partial frames after a cancelled drive call.
- Native QUIC send buffers share the room's encoded control frames during
  normal broadcasts and planned restarts.
- Native QUIC servers send one datagram per transmit to limit per-connection
  UDP packet assembly buffers.
- Native clients allocate receive error payloads on demand and use less
  spare capacity when the member list grows.
- Guest departures send a compact member-removal update to native clients that
  advertise support. Other clients receive a complete room snapshot.

### Fixed

- The room ignores stale skip requests after a queue-head change or group
  seek, including a delayed duplicate of a manual skip.

- The server now handles scheduled skips and rate changes. Pause and restart
  preserve the nominal speed. Back up room state before upgrading because old
  binaries cannot read records with a non-default speed or pending skip.
- Clients wait for a new timeline after the queue head changes. A suspended
  browser audio context no longer reports readiness.
- The browser listener retries ephemeral TCP/UDP port collisions.
- The CLI catches missing option values and invalid UTF-8 arguments and
  refuses to start `--track` over an existing queue.

- `serve`, `serve-web` and `serve-node` report the first invalid option in command-line
  order. Required combinations such as checkpoint options with `--state-dir` are
  checked after all options have been read.
- Build the iOS smoke app for ARM64 on Apple Silicon simulators.
- Release assembly accepts integral totals from PowerShell's Windows test
  receipt and records the verified integer count in the release manifest.
- The local capacity coordinator stops remaining test processes when the node
  or a generator fails during measurement and reports the failing exit code.
- Rooms without accepted drift reports leave no empty series in `/metrics`.
  Regular scrapes expire idle per-room drift series.
- `lmp-core`: saturate both clock mappings when an extreme offset or a
  degenerate inverse would overflow the intermediate sum.
- Clamp applied clock skew to ±500 ppm and reject timelines with invalid
  playback rates.
- Rebalancing releases the catalog write lock even when a concurrent child
  process inherited a descriptor for the lock file.
