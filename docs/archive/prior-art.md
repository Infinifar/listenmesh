> **October 2026 design study.** See the [current stack](../stack.md) for adopted dependencies.

# Prior art

What already exists, and what LMP takes from it. Versions and dates are as of this
study (2026-10); star counts are approximate.

## Standards

| Work | Status | Takeaway for LMP |
|---|---|---|
| [RFC 7272 — Inter-Destination Media Synchronization (IDMS) Using RTCP](https://www.rfc-editor.org/rfc/rfc7272.html) | IETF Proposed Standard | The only standards-track document that explicitly covers watching/listening together. A server distributes a **common target playout point**; endpoints report their playout information. LMP keeps the model (common target + reports → `Timeline` + `ReportDrift`) but drops the RTP binding, which is why IDMS is effectively unimplemented in apps. |
| [W3C Open Screen Protocol](https://www.w3.org/TR/openscreen-application/) | Draft, actively updated | Cross-device media presentation, not multi-user timeline control. Study its **capability negotiation** — LMP's `Hello.caps` follows the same "advertise, then pick" shape. |
| [Apple GroupActivities](https://developer.apple.com/documentation/groupactivities) / [AVPlaybackCoordinator](https://developer.apple.com/documentation/avfoundation/avplaybackcoordinator) (SharePlay) | Proprietary, documented | The only documented **hostless** model: participants agree on a clock base (`hostClockTime`) instead of broadcasting positions; 256 KB messenger payload cap; the coordinator **suspends the whole group** during seeks and buffering. Takeaway: hostless is viable and elegant (reserved mode in `protocol.md` §3.2); group suspension is the right seek semantics (§6.5); LMP's 256 KiB message cap mirrors the payload cap. |
| [RFC 3550 — RTP/RTCP](https://www.rfc-editor.org/rfc/rfc3550) | Internet Standard | The canonical media-clock ↔ wall-clock mapping (RTCP SR) and reception statistics model. LMP's timeline (`base_host_time ↔ base_pos_ms`) is the same mapping, on a monotonic clock. |

## Open implementations

| Project | Takeaway |
|---|---|
| [Syncplay](https://github.com/Syncplay/syncplay) (v1.7.6, 2026-08) | Self-designed TCP + JSON client/server; rooms, a `ready` set, latency compensation. Closest to the **business semantics** of group listening — source of LMP's readiness model (`SetReady`). |
| [Snapcast](https://github.com/snapcast/snapcast) (v0.35.0, 2026-03, now under the snapcast org) | The server emits **time-stamped audio chunks**; clients schedule playback by timestamp. Far more jitter-tolerant than "broadcast currentTime". This is how LMP's `control+relay` profile works (ADR-0001). |
| [Metrolist metroserver](https://github.com/MetrolistGroup/metroserver) (Go, commits through 2026-10) | The single best source of hard-won edge cases; read its commit log. Drift reports, a **desync canary**, a monotonic playback clock, **host failover after 30 s to the lowest-RTT deputy with reclaim on reconnect**, reconnect **replacing a half-dead socket**, a `server_restarting` notice + **1012** close, duration treated as metadata (**no clamping**), track ids treated as **opaque**. Every one of these is normative in LMP (§3.4, §3.5, §6.7, §6.8, §7.3, ADR-0003). |
| [Jellyfin SyncPlay](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/SyncPlayController.cs) | REST + WebSocket API, documented; the clearest **host-model** API surface. Used as the API-design control group: per-action REST endpoints vs. LMP's single intent message with scheduled effect time. |
| [Web-SyncPlay](https://github.com/Web-SyncPlay/Web-SyncPlay) (~90★) | Browser-based synchronized playback over WebRTC + relay — the minimal viable web shape; informs the WebTransport → WebSocket fallback (#14). |
| [local-party](https://github.com/sheldor1510/local-party) (~249★), [KoalaSync](https://github.com/Shik3i/KoalaSync) (~98★) | Local-file / browser-extension watch parties. Study how they solve "no shared time base for local files" — the motivation for the optional `Content.fingerprint` (match local copies, then solve offset). |
| [Duetto](https://github.com/avisforevelyn/Duetto) (~73★), [eryu](https://github.com/sebastianevan200-stack/eryu) (~79★), [koni](https://github.com/serkanqltun-hub/koni) (Rust/Tauri) | Recent small self-hosted group-listening apps. All hand-rolled socket events, no spec, short lifespans. **This is the gap LMP fills**: cite them as motivation, not dependencies. |

## Rust infrastructure

See [`stack.md`](../stack.md) for pinned choices and rationale: iroh, quinn, tokio,
postcard, quanta, cpal, rubato, opus, symphonia, metrics, tracing, and
[ntpd-rs](https://github.com/pendulum-project/ntpd-rs) (reference only).

## What none of them provide

1. A written, versioned, transport-independent **specification** that third parties
   can implement.
2. **Skew** estimation (not just offset) on a monotonic clock.
3. A **device media clock** with resampling-based correction.
4. **Epoch/revision** semantics that make failover, reconnect and restart
   self-healing.
5. **Conformance vectors**.

## Dependency candidates from the original stack notes

| Crate | Version at study | Milestone | Role |
|---|---|---|---|
| [iroh](https://crates.io/crates/iroh) | 1.4.1 (2026-10) | M1+ | QUIC with hole punching, relays and content addressing — the foundation for P2P rooms without building a STUN/TURN ecosystem. |
| [rkyv](https://crates.io/crates/rkyv) | — | later | Zero-copy decoding on hot paths (relay profile) if profiling justifies it; postcard stays the canonical encoding. |
| [opus](https://crates.io/crates/opus) | — | M2+ | Encoded chunks for the `control+relay` profile. |
| [tracing](https://crates.io/crates/tracing) | — | M3+ | Structured logs for operations such as reconnect and authority changes. |
