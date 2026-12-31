# Roadmap

Use [GitHub issues](https://github.com/Infinifar/listenmesh/issues) for work
in progress and [protocol §8](protocol.md#8-precision-targets) for the targets.
Keep individual runs in the measurement reports. The
[December 2026 snapshot](archive/roadmap-2026-12.md) preserves the original
acceptance criteria, issue mapping and experiment logs, including failed runs.

## M0 — Scaffolding and spec

The baseline is the [protocol draft](protocol.md), [architecture decisions](adr/)
and [wire vectors](../crates/lmp-conformance/README.md#validate-a-codec).
Check the [CI run](https://github.com/Infinifar/listenmesh/actions/workflows/ci.yml)
for the revision under review. Run `cargo test --locked -p lmp-core clock`
for the [skew error target](clock-sync.md#7-validation) of **less than 5 ppm**.

## M1 — Two clients, one room

**Open measurement.** Play the same marked WAV on two machines on one LAN
for ten minutes. Include late join, pause, resume and seek. Capture both
wired analog outputs on separate channels of a shared recorder. Record
event times and the guest's rendering onset. Require every expected marker
on both channels during shared playback, including the first after each
transition, and a maximum absolute skew **below 50 ms**.

Follow the [two-machine procedure](../crates/lmp-cli/README.md#measure-two-machines-on-a-lan).
The [digital captures](playback-measurements.md) establish timing on a shared
PipeWire clock. Independent analog outputs still need measurement.

## M2 — Media clock

[Issue #10](https://github.com/Infinifar/listenmesh/issues/10) needs a
30-minute steady-state run on two machines playing the same local file.
Verify **P95 skew below 15 ms** using the drift histogram and acoustic
loopback, rate correction within ±0.5% and no audible artifacts. Record
the [canary and output measurements](media-clock.md#7-desync-canary-and-acceptance)
and the listening result together.

## M3 — Session resilience

Keep playback continuous on surviving clients through host loss, a
client network blackhole and server restart. Each client must return to
**less than 50 ms** skew within **10 seconds** of each event and reject
stale epochs. [QUIC tests](../crates/lmp-cli/tests/quic_room.rs) cover
stale messages. Reproduce the audio check in an isolated Linux PipeWire
session with `pactl`, `parec` and `paplay` using a fresh output directory.

```sh
cargo build --locked -p lmp-cli
python3 -B tools/m3_chaos.py --output-dir target/m3-evidence
python3 -B tools/m3_chaos.py --verify-capture target/m3-evidence
```

## M4 — Scale and SDKs

- **Browser fallback.** [Issue #14](https://github.com/Infinifar/listenmesh/issues/14)
  requires the M1 skew target over WebSocket in the same region. Measure
  both machines with a shared analog recorder. The [loopback scenarios](../web/README.md#loopback-verification)
  cover WebTransport fallback and room recovery.
- **Mobile playback.** [Pair Android and iOS in one room](opensubsonic.md#pair-an-android-player-and-an-iphone)
  using separate accounts. Verify seeks, repeated entries and recovery on
  physical devices. Separate Android and iOS runs leave this pairing open.
- **Scale.** The exit test requires **at least 5,000 rooms with at least
  200 members each on one node** and **control latency below 50 ms P99**.
  The [100,000-connection report](capacity-validation.md) covers 500 full
  rooms. Some rooms exceeded the target despite lower pooled P99s. The
  [full-size plan](../crates/lmp-conformance/README.md#measure-capacity-on-one-node)
  was only a dry run.
- **Integration.** Check the independent [Python codec](../crates/lmp-conformance/README.md#validate-a-codec),
  the [published Rust crate](https://crates.io/crates/lmp-core) from a fresh
  consumer and the [Swift and Kotlin SDKs](../sdk/README.md#run-the-language-tests)
  against the release being evaluated.
