# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
The **protocol** is versioned separately via the envelope `ver` field; see
[`docs/protocol.md` §9](docs/protocol.md#9-versioning-and-evolution).

## [Unreleased]

### Added

- [QUIC, WSS and mixed load tests](docs/capacity-validation.md) for up to
  100,000 connections on one node, with Linux resource sampling and
  a separate multi-room restart drill.
- Android and iOS connectors expose wrong-node and room-storage errors.
  [Choose a trusted route](sdk/room-client.md#recover-from-a-routing-error-014-preview)
  to resume the membership without replaying commands.
- Media3 and AVPlayer can stream OpenSubsonic tracks using each local
  account. New tests cover permissions, cancellation, range requests,
  late joins and repeated tracks with a [Navidrome fixture](docs/navidrome-fixture.md).
- Media3 and AVPlayer now support optional next-track preparation and
  explicit interruption recovery. The two-Android test drops the guest's
  room connection and checks identity and position after reconnecting.
- [Maven and remote SwiftPM preparation](docs/mobile-distribution.md) with
  version-pinned consumer examples and upgrade and rollback checks.
- A single leased node can serve multiple WSS listeners and native QUIC
  rooms. Browser clients can [select and retry trusted listeners](docs/room-discovery.md)
  for the same room owner. The node can restrict admission to
  [listed rooms with individual tokens](crates/lmp-cli/README.md#share-rooms-with-mobile-and-web-clients).

### Changed

- Local and CI runs share [offline documentation and wire checks, Linux
  tooling fixtures and workspace checks](CONTRIBUTING.md#build-and-test).
- Mobile release checks record both the source and packaging commits,
  validate the archives and test streaming playback in a minified Android app.
  The Android library has its own Kotlin module name.

## [0.1.3] - 2026-12-26

### Added

- The [Android AAR and iOS Swift package](sdk/README.md#install-a-mobile-sdk)
  were added to the release after tagging. Both include the native library,
  bindings and player adapters. See the [build history](docs/archive/mobile-sdk-v0.1.3.md).
- The [Kotlin and Swift room SDK](sdk/room-client.md) joins WebSocket rooms,
  follows the shared queue, schedules host commands and resumes membership
  after a disconnect. Android and iOS connectors manage the socket and
  timer. Applications can still supply their own transport.
- [Media3 ExoPlayer](sdk/android/media3.md) and [AVPlayer](sdk/ios/adapters.md)
  now have player adapters. The Android paired smoke test runs MediaPlayer
  and ExoPlayer against the same TLS room. The AVPlayer adapter reports
  failed tracks separately from natural completion and can retry at the
  latest room position, including after the app replaces a failed player.
- [Room links](sdk/room-client.md#share-a-room) check the service and library
  aliases selected on the receiving device. Credentials stay local.
- `PlayerAdapter` connects playback targets with decoder feedback. The
  [Android example](sdk/android/README.md#use-roomclient) uses the interface
  for OpenSubsonic and Navidrome playback and retains its manual mode.
- Rust apps can use `lmp_client::web::WebSession` without the QUIC feature.
  These additions use the existing v0 wire format.
- The `lmp-core` 0.1.3 package points to the matching protocol draft and
  installation instructions. Its public Rust API is unchanged.

### Fixed

- Android MediaPlayer now pauses when the room suspends playback, even if
  a corrective seek is still waiting for audio data.

## [0.1.2] - 2026-12-25

### Fixed

- Seeking cancels a scheduled skip for the previous playhead, even when the
  skip was due before the seek would have taken effect. Appending songs,
  pausing and changing speed preserve a valid skip.
- Restarting a room no longer revives a skip invalidated by a seek. A
  v0.1.1 timer is cancelled if its original playhead cannot be confirmed.
- The browser host retries a failed automatic skip and can advance again
  after reconnecting. Seeking just before the end of a song now moves the
  decoder out of its ended state.
- Local browser playback waits for the group seek time before reporting
  readiness and stops the previous queue entry when the same file repeats.
- The OpenSubsonic adapter rejects unsolicited partial responses and empty
  audio responses. Invalid byte ranges release the upstream download.

### Upgrade notes

- **Back up the private state directory before upgrading.** Version 0.1.1
  cannot read the new scheduled skip records. Use the backup for rollback.
  See [room storage](docs/adr/0011-write-behind-room-storage.md#scheduled-skips-across-restarts).
- The network protocol stays at v0. The `lmp-core` 0.1.2 package updates the
  reference links and installation instructions. Its Rust API is unchanged.

## [0.1.1] - 2026-12-13

### Added

- The [browser demo](web/README.md) and [Android player example](sdk/android/README.md)
  stream from OpenSubsonic servers, including Navidrome. Each device uses its
  own account and prepares the next track. See the [two-user walkthrough](docs/opensubsonic.md).
- The browser supports byte-range seeking, playback speed controls, manual
  skips and automatic advancement by the host when a track ends.

### Changed

- The room schedules skips and speed changes. Native playback follows the room
  rate through resampling. Pause and restart preserve the selected speed.
- **Back up persistent room state before upgrading.** Older binaries cannot
  read records saved with a non-default speed or a pending skip.
- The release tools now generate short CLI archive names directly and check
  the tag version against the packaged crate. The wire format stays at v0.

### Fixed

- A delayed skip can no longer advance a different track after a queue change
  or group seek. Clients wait for a new timeline when the queue head changes.
- A suspended browser audio context no longer reports readiness. A failed
  preload can be retried when the next track becomes current.
- Seeking to the end or changing speed near the end of a song no longer
  stalls queue advancement. The native player filters out frequencies that
  would otherwise fold back into the audible range at high speeds.
- The browser listener retries ephemeral TCP/UDP port collisions.
- The CLI checks missing values and invalid UTF-8, reports server option errors
  in argument order and checks the queue before starting a suggested track.
  Single-room servers share validation, startup and shutdown handling.
- The iOS smoke app targets ARM64 on Apple Silicon simulators. The test
  allows for cold starts and reports the timing of each simulator command.

## [0.1.0] - 2026-12-04

### Added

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
