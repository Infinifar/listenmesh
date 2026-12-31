# ListenMesh Protocol (LMP) — Specification

| | |
|---|---|
| Status | **Draft**, wire version `0` (pre-1.0; MAY change incompatibly) |
| Acceptance tests | [Roadmap](roadmap.md) |
| Reference implementation | [`crates/lmp-core`](../crates/lmp-core) |
| Companion documents | [`clock-sync.md`](clock-sync.md), [`media-clock.md`](media-clock.md), [`threat-model.md`](threat-model.md), [ADRs](adr/) |

## Table of contents

1. [Introduction](#1-introduction)
2. [Layer model](#2-layer-model)
3. [Roles and authority](#3-roles-and-authority)
4. [Clock layer (L1)](#4-clock-layer-l1)
5. [Messages](#5-messages)
6. [Session and timeline semantics](#6-session-and-timeline-semantics)
7. [Media alignment algorithms](#7-media-alignment-algorithms)
8. [Precision targets](#8-precision-targets)
9. [Versioning and evolution](#9-versioning-and-evolution)
10. [Security considerations](#10-security-considerations)
11. [Pitfalls (informative)](#11-pitfalls-informative)

---

## 1. Introduction

### 1.1 Purpose

LMP lets a group of people listen to the same media at the same time, each on their
own device, regardless of where the media comes from. It specifies how participants
agree on a **room clock**, on **what** plays (the queue) and on **when** it plays (the
timeline), and how a room survives host loss, reconnects and server restarts.

LMP does not specify how media is obtained, decoded or licensed. Each client fetches
media on its own (`control-only` profile) or receives it from a self-hosted relay
(`control+relay` profile); see [ADR-0001](adr/0001-control-data-plane-split.md).

### 1.2 Conventions

The key words **MUST**, **MUST NOT**, **REQUIRED**, **SHALL**, **SHALL NOT**,
**SHOULD**, **SHOULD NOT**, **RECOMMENDED**, **MAY** and **OPTIONAL** in this document
are to be interpreted as described in [BCP 14](https://www.rfc-editor.org/info/bcp14)
([RFC 2119](https://www.rfc-editor.org/rfc/rfc2119),
[RFC 8174](https://www.rfc-editor.org/rfc/rfc8174)) when, and only when, they appear in
all capitals.

Sections marked *(informative)* are not normative.

### 1.3 Terminology

| Term | Meaning |
|---|---|
| **Room** | A named group of members that share a queue and a timeline. |
| **Member** | A client that has completed the join handshake for a room. |
| **Host** | The member that holds authority over the timeline and queue (§3). |
| **Deputy** | The member that would become host on failover. |
| **Room clock** | The server's monotonic clock, in nanoseconds; the common time base (§4.1). |
| **Local clock** | A client's monotonic clock, in nanoseconds (ADR-0005). |
| **Host time** | A point on the room clock (`HostTime`). Not related to the *host* role. |
| **Timeline** | `(base_host_time, base_pos_ms, rate)`: the mapping from room clock to media position (§6.4). |
| **Intent** | A request to change playback (`Play`, `Pause`, `Seek`, …), optionally scheduled (§6.3). |
| **Snapshot** | The complete room state at a single revision (§6.1). |
| **Epoch / revision** | Session version counters (§6.2, ADR-0004). |
| **Skew** | Difference between the room-clock and local-clock *rates*, in ppm. |
| **Drift** | Difference between the rendered media position and the derived position. |

### 1.4 Design priorities

In order: (1) correctness of time alignment, (2) media-source agnosticism,
(3) resilience, (4) performance, (5) evolvability. When requirements in this document
conflict, the higher priority wins.

---

## 2. Layer model

### 2.1 Layers

```
L4 Content   : opaque content reference { provider, id, duration_hint, fingerprint? }
L3 Timeline  : playhead (base_pos_ms, base_host_time, rate), queue with revisions
L2 Session   : room, membership, host model, epoch, snapshot
L1 Clock     : room-wide clock base + offset/skew estimation
L0 Transport : QUIC datagram (probes) + QUIC stream (control);
               web fallback WebTransport, then WebSocket
```

Each layer only depends on the layers below it. In particular, L3 MUST NOT depend on
any property of L4 beyond the opaque reference: an implementation MUST be able to run
the timeline for content whose bytes it never sees (ADR-0003).

### 2.2 Transport bindings (L0)

An LMP connection carries two logical channels:

- a **control channel**: reliable, ordered, carrying one encoded envelope per message
  (§5.2);
- a **probe channel**: carrying `Probe` / `ProbeReply` only, unreliable if possible.

Bindings, in negotiation order:

| Binding | Control channel | Probe channel | Status |
|---|---|---|---|
| QUIC ([RFC 9000](https://www.rfc-editor.org/rfc/rfc9000)) | one bidirectional stream, each message prefixed with its length as a QUIC varint | DATAGRAM frames ([RFC 9221](https://www.rfc-editor.org/rfc/rfc9221)), one envelope per datagram | normative for M1 |
| WebTransport | one bidirectional stream, same framing as QUIC | WebTransport datagrams | M4 ([#14](https://github.com/Infinifar/listenmesh/issues/14)) |
| WebSocket | one binary message per envelope | same socket (stream-timestamped) | M4 ([#14](https://github.com/Infinifar/listenmesh/issues/14)) |

Requirements:

1. A client MUST indicate its probe channel in `Hello.clock_req.transport`
   (`Datagram` or `Stream`). Probes carried on a head-of-line-blocked channel
   (`Stream`) are lower quality; the estimator SHOULD weight them accordingly.
2. The **room** is selected by the binding (for example the QUIC/WebTransport URL path
   or the WebSocket URL), not by `Hello`. The `RoomId` echoed in the snapshot is opaque.
3. A planned server restart MUST close connections with application close code
   **1012** ("service restart", as in WebSocket); QUIC and WebTransport bindings use the
   same numeric application error code.
4. Bindings MUST deliver whole envelopes; LMP never splits a message across frames
   at the protocol level.

The padded native v0 binding negotiates ALPN `lmp/0.1`. The client opens the control
stream and sends `Hello` first. A QUIC datagram carries one `Probe` or
`ProbeReply` envelope. Native clients send a padded 64-byte request with a
one-byte envelope length, the encoded `Probe`, and zero padding. Replies are
compact envelopes. The server also accepts compact requests and drops them
when the reply would exceed their byte budget. A single-room listener selects
its room by UDP endpoint. See [ADR-0007](adr/0007-quinn-tokio-room-transport.md)
and the [padded request vector](../crates/lmp-quic/tests/golden/probe-v0.1.hex)
for `Probe{seq: 1, t0: 1000000007}` at epoch 3, revision 5.

A sharded native QUIC listener requires the `x.lmp.room-route` capability in `Hello` and
its matching reliable extension after the optional membership proof. Use the
`Hello` epoch and revision. The payload is the opaque room ID as 1–512 UTF-8
bytes. The native client can route to the indicated node before connecting.
A node receiving an authorized request for a room assigned elsewhere closes with QUIC
application code 14. Clients can resolve the room against their latest trusted
routing table before retrying. Code 15 signals that the owner could not open
the requested room. See [ADR-0012](adr/0012-native-room-shards.md)
and the [route frame vector](../crates/lmp-quic/tests/golden/room-route-v0.1.hex)
for room `β/room` at epoch 3, revision 5.

#### Browser bindings

Use a trusted TLS endpoint and the canonical path `/rooms/<room-hex>` on both
bindings. `<room-hex>` is the lowercase hexadecimal encoding of the room ID's
1–512 UTF-8 bytes. For example, `β/room` maps to `/rooms/ceb22f726f6f6d`.
The server rejects query strings and checks that the browser's `Origin` matches
the configured page origin exactly.

Clients try **WebTransport over HTTP/3** first, with unreliable datagrams
required. The browser opens one bidirectional stream and prefixes each control
envelope with its QUIC varint length. It sends padded 64-byte probe requests as
WebTransport datagrams and receives compact replies. It sends `Probe` messages
only on the negotiated probe channel. A client that cannot open the transport
tries **WebSocket over TLS** on the same authority and path. Negotiation finishes
before the client sends `Hello`. WebSocket uses subprotocol `lmp.v0`, with one
envelope per binary message and a 256 KiB cap per envelope on either binding.

Advertise `x.lmp.clock.datagram` with `Hello.clock_req.transport = Datagram`
on WebTransport, or `x.lmp.clock.stream` with `Stream` on WebSocket. On both
bindings advertise `x.lmp.membership` and `x.lmp.web-membership`. The first
reliable envelope is `Hello`, followed by the §6.7 membership extension at the
same epoch and revision. The proof payload starts with a flag byte. Bit 0
signals a 32-byte resume secret and bit 1 signals a 32-byte admission token.
Those byte strings follow in that order when present. A zero byte is a fresh,
uncredentialed join. After admission the server sends `Welcome`, then a
`x.lmp.web-membership` extension carrying the 32-byte resume secret at the
`Welcome` epoch and revision. The browser uses that secret when reconnecting
over either binding. It must keep the secret private.

| Meaning | WebTransport session close code | WebSocket close code |
|---|---:|---:|
| Explicit departure | 0 | 1000 |
| LMP protocol or admission error | 1 | 1002 |
| Superseded membership | 10 | 4010 |
| Resume expired | 11 | 4011 |
| Admission rate limit | 12 | 4012 |
| Control rate limit | 13 | 4013 |
| Room assigned to another node | — | 4014 |
| Room storage unavailable | — | 4015 |
| Planned restart (§6.8) | 1012 | 1012 |

WebTransport sends the application code in the HTTP/3 session close capsule.
When a resume expires, the browser can retry with the same client ID and its
admission token, omitting the expired secret.
The single-room browser listener uses UDP and TCP on the same port.
See [ADR-0013](adr/0013-browser-transport.md).

The sharded node's optional WSS listeners use the same canonical room path,
subprotocol and membership handshake. Only native QUIC needs the route
extension. A node checks both transports against the same placement ring.
When a join token is configured, a non-owner reports a routing error only
with a valid join token. Otherwise it returns a generic admission error
(QUIC 1 or WSS 1002). The owner can also verify a resume secret on its own.
Use a trusted directory of endpoints for the current owner before presenting
credentials. A routing error carries no redirect address.

---

## 3. Roles and authority

### 3.1 Server

The server owns the room clock, orders all state changes, assigns revisions and
epochs, and is the only sender of `Timeline`, `QueueChanged`, `HostChanged`,
`Welcome`, `Resync` and `ServerRestarting`. The server validates intents against the
authority rules below; it is not a passive relay.

### 3.2 Host modes

| Mode | Authority | Status in v1 |
|---|---|---|
| `single-host` | exactly one member (the host) may issue intents; others MAY `Suggest` | **Normative** |
| `co-host` | a set of members may issue intents; conflicts ordered by the server | Reserved |
| `hostless` | every member may issue intents; the server orders them; agreement on the clock base (cf. SharePlay) | Reserved |

A v1 server MUST implement `single-host` and MUST advertise only the modes it
implements. A client MUST NOT assume `co-host` or `hostless` semantics unless the
snapshot's `host_mode` says so. The reserved modes keep their wire tags (§5.6) so
that they can be specified later without a version bump.

### 3.3 Authority rules (`single-host`)

1. Only the host's `Intent` messages change the timeline. The server MUST ignore
   intents from other members (it MAY reply with an `x.lmp.` error extension).
2. Any member MAY `Suggest`; the server (by policy, possibly host approval) decides
   whether and where the track enters the queue.
3. The server itself MAY change state without a host intent: advancing the queue at
   end of track, group-seek resume (§6.5), failover (§3.4), moderation.

### 3.4 Host failover

1. The server tracks host liveness. Any message or probe from the host counts as
   activity.
2. After **30 s** without host activity, the server MUST transfer authority to the
   **deputy**. Rank eligible, ready and buffered members (`SetReady{ready: true}`)
   by smoothed RTT and break ties by the byte-wise smallest `client_id`.
   The reference server requires two seconds of membership before a deputy
   can be elected. A connection replacement keeps that membership age.
   Restored memberships keep their age when the checkpoint records it. If
   tenure delays a ready deputy, the room retries when the deputy qualifies.
3. On transfer the server MUST increment `epoch`, and MUST broadcast
   `HostChanged{epoch, new_host, reason: HostSilent}` to all members. An
   election deferred by tenure uses `ServerDecision` on completion.
4. If no member is eligible, the room keeps no host (`host = None`); playback
   continues on the current timeline and the queue still advances.
5. A host that leaves explicitly causes an immediate transfer with `reason: HostLeft`.
6. Clients MUST discard messages with an epoch lower than the latest they have seen
   (ADR-0004). This is what makes failover safe against late messages from the old
   authority.

Implementation: [#8](https://github.com/Infinifar/listenmesh/issues/8).

### 3.5 Reclaim

A former host that reconnects (§6.7) within the **reclaim window** (RECOMMENDED: 10
minutes after failover) MAY request authority back by sending the reserved extension
message `x.lmp.host.reclaim` (empty payload). The server SHOULD grant it unless the
room policy forbids it; granting increments `epoch` and broadcasts
`HostChanged{reason: Reclaimed}`. Outside the window, the server MUST ignore the
request.

Reclaim is bound to the `client_id` *and* to the resume credential defined in
[#16](https://github.com/Infinifar/listenmesh/issues/16); a bare `client_id` MUST NOT
be sufficient once credentials exist.

---

## 4. Clock layer (L1)

### 4.1 Room clock

1. The room clock is the server's **monotonic** clock in nanoseconds. Wall-clock time
   (`SystemTime`, NTP-disciplined time, time zones) MUST NOT be used on the timeline or
   probe paths (ADR-0005).
2. The room clock's origin is arbitrary. It is only guaranteed continuous **within one
   connection**. A server restart or room migration MAY change it; such events also
   increment the epoch.
3. A client MUST reset its clock estimate on every new connection and MUST NOT carry
   room-clock values (e.g. a scheduled `at_host_time`) across connections; the new
   `Welcome` snapshot supersedes them.

### 4.2 Probe exchange

A client measures the room clock with NTP-style four-timestamp exchanges:

```
client  t0 ──Probe{seq, t0}──────────────▶ t1  server
        t3 ◀──ProbeReply{seq, t0, t1, t2}── t2
```

- `t0`, `t3`: client local clock (ns). `t0` is opaque to the server and MUST be echoed
  unchanged.
- `t1`, `t2`: room clock at receive and transmit. The server SHOULD take `t1` as early
  and `t2` as late as possible in its processing path.
- For datagram probes a `ProbeReply` MUST fit in the bytes of the request,
  including padding. For reliable probes it MUST fit in the encoded request size
  plus 16 bytes. On WebSocket the server takes `t1` after reading the message
  and `t2` when the writer is ready to send the reply. The server MUST rate-limit
  probes per connection (§10).
- Probes MAY be lost. Clients MUST NOT retransmit probes; they send new ones.

Per exchange:

$$\theta = \frac{(t_1 - t_0) + (t_2 - t_3)}{2}, \qquad \delta = (t_3 - t_0) - (t_2 - t_1)$$

where θ is the offset (room − local) at the local midpoint and δ the round-trip delay.
Exchanges with `t3 < t0`, `t2 < t1` or `δ < 0` MUST be discarded.

### 4.3 Offset and skew estimation

A conforming client MUST estimate both offset and skew; offset alone is insufficient
because local and room clocks run at different rates (tens of ppm). The RECOMMENDED
algorithm, implemented by `lmp_core::clock::ClockEstimator` and specified in
[`clock-sync.md`](clock-sync.md):

1. Keep a sliding window of samples (RECOMMENDED: 256).
2. Keep the **lowest-ranked third** of the window (at least 3 samples). Rank by
   RTT and add a penalty for stream timestamps.
3. Fit `θ(t) = a + b·(t − t̄)` by weighted least squares over the kept samples.
   Use a smaller weight for stream timestamps. `b·10⁶` is the skew in ppm. Skew
   MUST NOT be applied until the kept samples span at least 2 s.
4. Extrapolate: `room(t) = t + a + b·(t − t̄)`.

Any other algorithm MAY be used if it meets the targets in §8.

### 4.4 Probe scheduling

1. **Cold start**: 10 probes at 10 Hz immediately after `Welcome`.
2. **Steady state**: 1 probe per second.
3. **Adaptive**: when jitter is detected (residual RMS growth, RTT dispersion or a loss
   streak), the client MAY raise the rate up to **10 Hz**, and MUST fall back to 1 Hz
   with hysteresis once the network is quiet.
4. Clients MUST NOT exceed 10 Hz. Servers MAY drop probes above
   `Hello.clock_req.max_probe_hz` or above 10 Hz.

Implementation: [#2](https://github.com/Infinifar/listenmesh/issues/2).

---

## 5. Messages

### 5.1 Envelope

Every message is wrapped in:

```
Envelope { ver: u16, epoch: Epoch(u64), rev: Rev(u64), body }
```

- `ver` — wire version; this document defines `0`.
- `epoch`, `rev` — the sender's view of the session (§6.2). Clients send the latest
  values they have seen; the server sends current values.
- A receiver MUST discard an envelope whose `epoch` is lower than its current epoch.

### 5.2 Canonical encoding

The canonical encoding is [postcard 1.x](https://postcard.jamesmunns.com/wire-format)
applied to the types in `lmp_core::message`:

- unsigned integers > 8 bits: LEB128-style varint; `u8` and `bool` as one byte;
- `Option<T>`: `0x00` (none) or `0x01` followed by `T`;
- strings and byte sequences: varint length, then bytes (strings are UTF-8);
- sequences: varint count, then elements;
- enums: varint **variant index** (declaration order), then the variant's fields;
- structs: fields in declaration order, no names, no padding;
- fixed arrays (`ClientId`): raw bytes, no length.

Rules:

1. One envelope per binding frame (§2.2). Encoded size MUST NOT exceed **256 KiB**.
2. Decoders MUST check `ver` (the first varint) before decoding the body, and MUST
   reject unknown versions, malformed input and **trailing bytes**.
3. There is no floating point on the wire. `Rate` is fixed-point in millionths
   (`1 000 000` = 1.0×).
4. The [hex vectors](../crates/lmp-conformance/vectors/v0.hex) and
   [JSON descriptions](../crates/lmp-conformance/vectors/v0.json) are normative
   examples of this encoding. The [layout](../crates/lmp-conformance/vectors/v0.schema.json)
   records field and variant order. Encoders MUST match the accepted bytes.
   Decoders MUST reproduce the accepted envelopes and reject the invalid cases.

Hand-decoded `Timeline` envelope

```
00          ver = 0
03          epoch = 3
11          rev = 17
03          ServerMessage tag 3 = Timeline
ac 02       base_host_time = 300
90 c8 02    base_pos_ms = 42000
c0 84 3d    rate = 1_000_000 (1.0×)
11          rev = 17
```

### 5.3 Message table

| Dir | Tag | Message | Fields | Purpose |
|---|---|---|---|---|
| C→S | 0 | `Extension` | `name, payload` | Vendor extension (§5.7) |
| C→S | 1 | `Hello` | `client_id, caps, clock_req` | First message; identity and capabilities |
| C→S | 2 | `Probe` | `seq, t0` | Clock probe (§4.2) |
| C→S | 3 | `SetReady` | `ready, buffered_until` | Readiness / buffering (§6.6) |
| C→S | 4 | `Suggest` | `track, client_seq` | Propose a queue entry |
| C→S | 5 | `Intent` | `action, at_host_time` | Playback intent (§6.3) |
| C→S | 6 | `ReportDrift` | `seq, local_pos_ms, expected_pos_ms` | Drift report (§7.3) |
| S→C | 0 | `Extension` | `name, payload` | Vendor extension (§5.7) |
| S→C | 1 | `Welcome` | `epoch, snapshot` | Join accepted, full state (§6.1) |
| S→C | 2 | `ProbeReply` | `seq, t0, t1, t2` | Clock probe reply (§4.2) |
| S→C | 3 | `Timeline` | `base_host_time, base_pos_ms, rate, rev` | New timeline (§6.4) |
| S→C | 4 | `QueueChanged` | `tracks, rev` | Complete new queue |
| S→C | 5 | `HostChanged` | `epoch, new_host, reason` | Authority moved (§3.4) |
| S→C | 6 | `Resync` | `snapshot` | Replace all session state (§6.1) |
| S→C | 7 | `ServerRestarting` | `retry_after_ms` | Planned restart (§6.8) |

`PlayAction` = `Play`(0) | `Pause`(1) | `Seek{pos_ms}`(2) | `SkipNext`(3) |
`SetRate{rate}`(4).

This is the complete core set. Everything else is an extension (§5.7).

### 5.4 Client-to-server messages

**`Hello{client_id, caps, clock_req}`** — MUST be the first message on a connection;
the server MUST close connections whose first message is anything else.
`client_id` is 16 random bytes generated once per installation or per room
membership and reused on reconnect (§6.7). `caps` lists supported versions
(inclusive range), profiles, host modes and extension names. `clock_req` states the
probe channel and the maximum probe rate. The server answers with `Welcome` or
closes the connection.

**`Probe{seq, t0}`** — §4.2.

**`SetReady{ready, buffered_until}`** — `ready = true` means the client can render
from the current timeline position without stalling. `buffered_until` is the media
position up to which data is available, if known. Clients MUST send `SetReady` on
every readiness change and during suspension (§6.5). A report for a group seek
must describe the target of the suspension at the sender's envelope revision.

**`Suggest{track, client_seq}`** — proposes `track` for the queue. The server answers
with `QueueChanged` (if accepted) whose effect the client correlates via `client_seq`
in an `x.lmp.` extension if needed; rejection is silent in v0.

**`Intent{action, at_host_time}`** — §6.3.

**`ReportDrift{seq, local_pos_ms, expected_pos_ms}`** — the position actually rendered
by the media clock and the position derived from the timeline at the same local
instant. Sent in answer to a canary request or periodically (RECOMMENDED: at most once
per 10 s).

### 5.5 Server-to-client messages

**`Welcome{epoch, snapshot}`** — membership granted; `epoch` MUST equal the envelope
epoch. The snapshot is complete (§6.1).

**`ProbeReply{seq, t0, t1, t2}`** — §4.2.

**`Timeline{base_host_time, base_pos_ms, rate, rev}`** — replaces the current
timeline. `rev` MUST equal the envelope `rev` and identifies the state change that
produced it. Applies to the head of the queue.

**`QueueChanged{tracks, rev}`** — replaces the whole queue (never a diff); `tracks[0]`
is the current track.

**`HostChanged{epoch, new_host, reason}`** — `epoch` MUST be greater than any
previous epoch and equal to the envelope epoch.

**`Resync{snapshot}`** — the client MUST discard its session state and adopt the
snapshot without resetting the clock estimate. An existing client with the
same current track keeps its active timeline until any future anchor in the
snapshot takes effect (§6.3).

**`ServerRestarting{retry_after_ms}`** — §6.8.

### 5.6 Common types

| Type | Definition |
|---|---|
| `ClientId` | 16 opaque bytes |
| `RoomId` | opaque UTF-8 string |
| `HostTime` | `u64`, room clock ns |
| `PosMs` | `u64`, media position ms |
| `Rate` | `u32`, millionths; `0` = stopped |
| `Epoch`, `Rev` | `u64` |
| `Content` | `{ provider: string, id: string, duration_hint: Option<u64 ms>, fingerprint: Option<Fingerprint> }` ([ADR-0003](adr/0003-opaque-content-references.md)) |
| `Fingerprint` | `{ algorithm: string, value: bytes }` |
| `QueueEntry` | `{ entry_id: u64, content: Content, added_by: Option<ClientId> }` |
| `Profile` | `ControlOnly`(0) \| `ControlRelay`(1) |
| `HostMode` | `SingleHost`(0) \| `CoHost`(1) \| `Hostless`(2) |
| `PlaybackState` | `Paused`(0) \| `Playing`(1) \| `Suspending`(2) |
| `HostChangeReason` | `HostSilent`(0) \| `HostLeft`(1) \| `Handoff`(2) \| `Reclaimed`(3) \| `ServerDecision`(4) |
| `ProbeTransport` | `Datagram`(0) \| `Stream`(1) |
| `Member` | `{ client_id, ready: bool, buffered_until: Option<PosMs> }` |
| `Snapshot` | `{ room, profile, host_mode, host: Option<ClientId>, state, timeline, queue, queue_rev, members }` |

`Content.provider` and `Content.id` are compared byte-wise and MUST NOT be parsed,
normalized or validated against any format. `duration_hint` is advisory: positions
MUST NOT be clamped to it, and the media's real length wins.

### 5.7 Extensions

1. Extension messages travel as `Extension{name, payload}` (tag 0 in both directions).
2. `name` MUST match `x.<vendor>.<name>[.<name>…]`: labels of ASCII lowercase letters,
   digits, `-` and `_`, at least a vendor and one name label, at most 128 bytes.
   Decoders MUST reject envelopes with invalid names.
3. The `x.lmp.` namespace is reserved for this project. It includes
   `x.lmp.host.reclaim` (§3.5), `x.lmp.resync`, `x.lmp.member-joined` and
   `x.lmp.member-left` (§6.1), and `x.lmp.membership` (§6.7).
4. Receivers that do not understand an extension MUST ignore it (and MUST NOT close the
   connection). Therefore an extension MUST NOT be required for correct operation of
   the core protocol.
5. Peers SHOULD only send extensions the other side advertised in `caps.extensions`
   (servers advertise theirs in an `x.lmp.caps` extension in a later draft).

---

## 6. Session and timeline semantics

### 6.1 Join and snapshot

1. A client joins by sending `Hello`. The server MUST reply with `Welcome` containing a
   **complete** `Snapshot`: timeline, queue, members, host, playback state, profile and
   host mode, all at a single revision.
2. Late joiners MUST be brought up to date by the snapshot alone. Incremental
   catch-up after join (replaying missed messages) is **prohibited**.
3. Until `Welcome` arrives, the client MUST NOT render the room's media.
4. The server MUST send `Resync` when it cannot guarantee that a member's state is
   current (outbox overflow, detected rev gap, epoch change without `HostChanged`,
   recovery after restart).
5. If a snapshot would exceed the maximum message size, the server MUST truncate the
   **queue tail** (never the head, members or timeline) and SHOULD expose the
   remainder via an extension.
6. A joined client MAY request a fresh snapshot with the empty-payload
   `x.lmp.resync` extension on the control channel, for example after detecting a
   revision gap or a decode error. A server that supports it answers with
   `Resync` at its current epoch and revision. The client should keep at most
   one such request outstanding. The reference implementation supports this
   extension on both sides.
7. For an ordinary new admission, the server MAY send existing clients that
   advertised `x.lmp.member-joined` an extension of that name in place of a
   membership snapshot. Its payload is the new member's raw 16-byte `ClientId`.
   The envelope carries the current epoch and the revision of the admission.
   At the next consecutive revision, the recipient adds that ID with `ready`
   false and no buffer horizon. A recipient ignores a replay at an already
   applied revision and requests `Resync` on a gap, a malformed payload or an ID
   already present at a new revision. Membership entries are keyed by ID.
   The newcomer still receives a complete `Welcome`, and peers without the
   capability or with an overflowed outbox receive a full snapshot.
8. When a guest leaves, the server MAY send remaining clients that advertised
   `x.lmp.member-left` an extension of that name in place of a membership snapshot.
   Its payload is the departed guest's raw 16-byte `ClientId`. The envelope carries
   the current epoch and the revision of the removal. At the next consecutive
   revision, the recipient removes that ID from the member list. The recipient
   ignores a replay at an already applied revision and requests `Resync` on a
   gap, a malformed payload, or an ID that is absent or belongs to the host or
   recipient. Peers without the capability or with an overflowed outbox receive
   a full snapshot. Authority changes continue to use `HostChanged` and `Resync`.

Implementation: [#6](https://github.com/Infinifar/listenmesh/issues/6).

### 6.2 Epoch and revision

Per [ADR-0004](adr/0004-epoch-and-revision.md):

1. Every session state change (timeline, queue, membership, readiness affecting the
   state machine, host) increments `rev` by at least 1.
2. Every authority transfer and every server restart or room migration increments
   `epoch`. `rev` is NOT reset by an epoch change.
3. Clients MUST discard messages whose envelope `epoch` is lower than the highest
   epoch seen on the current or a previous connection to the room.
4. Within an epoch, a client that receives a `Timeline` or `QueueChanged` with a `rev`
   lower than the one it holds for that state MUST ignore it. A client that detects a
   gap MAY wait for the next update; the server is responsible for sending `Resync`
   where needed.
5. A `ProbeReply` can report a newer envelope revision without carrying room
   state. It does not advance the client's applied state revision.

### 6.3 Intents and at_host_time

1. `at_host_time = None` means **best effort now**. The server MUST assign an
   effective time `t_eff = now + lead`, where `lead` covers the delivery latency to
   members (RECOMMENDED: max of members' smoothed one-way delay + 50 ms, capped at
   500 ms), and publish the resulting `Timeline` with `base_host_time = t_eff`.
2. `at_host_time = Some(t)` means **take effect at room-clock `t`**, so that all
   clients transition simultaneously. If `t` is already in the past when the server
   processes the intent, the server MUST treat it as `None`.
3. Clients MUST arm transitions on their local clock at `room_to_local(base_host_time)`
   and MUST NOT apply a timeline change on receipt if its `base_host_time` lies in the
   future.
4. Effects:

| Action | Resulting timeline (at `t_eff`) |
|---|---|
| `Play` | `base_pos = pos(t_eff)`, `rate = nominal` (default 1.0×) |
| `Pause` | `base_pos = pos(t_eff)`, `rate = 0` |
| `Seek{pos_ms}` | group seek suspension (§6.5) |
| `SkipNext` | queue head removed (`QueueChanged`), then `base_pos = 0`; follows the current play/pause state |
| `SetRate{rate}` | `base_pos = pos(t_eff)`, nominal rate = `rate` (if playing) |

The reference server applies a scheduled skip at its deadline and sends one
`Resync` carrying the updated queue, timeline and cleared member readiness.
This is the full-snapshot equivalent of `QueueChanged` and `Timeline` at the
same revision. A client can prefetch the next queue entry. If it receives the
snapshot late, it projects playback from the scheduled time. Skipping the
last entry leaves an empty, paused room at zero. A later skip request for
the same head replaces the timer. Pending transitions for the outgoing
track are discarded when it leaves the queue.

The reference server ignores a `SkipNext` whose envelope revision predates
the current queue head or the latest group seek, or exceeds the current room
revision. Accepting a group seek also cancels a skip scheduled for the
previous playhead that has not yet taken effect. This prevents a delayed
end-of-track event from undoing a seek or skipping another song. Appending
another queue entry leaves the current head and its pending skip valid.

The reference server accepts `SetRate` from 0.25× to 4× while playing.
Pause and resume preserve the nominal rate. Use `Pause` to stop playback.

Implementation: [#4](https://github.com/Infinifar/listenmesh/issues/4).

### 6.4 Timeline derivation

Per [ADR-0002](adr/0002-sync-clock-and-intent-not-position.md), the server never
broadcasts a current position as the source of truth. Each client derives:

$$\mathrm{pos}(t) = \mathrm{base\_pos\_ms} + \frac{(t - \mathrm{base\_host\_time}) \cdot \mathrm{rate}}{10^{6} \cdot 10^{6}} \text{ ms}$$

with `t` the current room-clock time in ns (`room(local_now)`, §4.3), `rate` in
millionths. For `t < base_host_time` the position is `base_pos_ms`. A zero rate keeps
the position at `base_pos_ms`. Compute the elapsed contribution with 128-bit
intermediates and round it down to whole milliseconds after applying the rate.
The result saturates at `u64::MAX` and MUST NOT be clamped to `duration_hint`.

End of track is detected by the **media** (decoder end-of-stream), not by comparing
against `duration_hint`. The host (or server, by policy) then advances the queue.

### 6.5 Group seek suspension

A seek is a group operation; clients MUST NOT seek independently during a group
transition.

1. On an authorized `Seek{pos_ms}`, the server assigns a new revision and
   publishes a `Resync` snapshot with `state = Suspending`, a zero-rate timeline
   anchored at `pos_ms` and the effective room time (§6.3), and cleared readiness
   for every member. A `Welcome` sent during suspension carries the same state.
   The snapshot state distinguishes a seek from an ordinary pause.
2. At the effective time, members seek locally, buffer, and report
   `SetReady{ready: true, buffered_until}`. The server ignores a report for a
   revision older than the current suspension, or newer than the room. A known
   buffer horizon below the target does not qualify as ready.
3. The reference room waits for every connected member up to a deadline of
   5 s from the suspension anchor. A new member can report readiness without
   extending that deadline. Once all are ready or the deadline expires, the
   server publishes one `Timeline` anchored at the target with a future effective
   time (§6.3). It restores the pre-seek rate, including `rate = 0` if the room
   was paused. An unready member can catch up from the resumed timeline once
   its media is available.
4. A new seek supersedes a pending group seek, uses a new revision and starts a
   fresh readiness window. The reference room ignores standalone `Play` and
   `Pause` intents until the group resume takes effect.
5. Local playback remains suspended until the scheduled resume time. During
   suspension, the drift controller (§7.1) MUST NOT seek.

A room revision identifies the state observed by the sender. Two distinct
seeks can share that revision. The reference server treats each authorized
`Seek` on the ordered control channel as a new request, which also cancels
any pending skip. On reconnect, use the new snapshot to decide whether a
seek is still needed. Replaying an old request can cancel a later skip.

Implementation: [#5](https://github.com/Infinifar/listenmesh/issues/5).

### 6.6 Readiness, buffering, and slow clients

Two different situations MUST be distinguished:

- **Buffering**: the member reports `ready = false` with advancing `buffered_until`.
  The group SHOULD wait for it during a suspension (up to the deadline).
- **Slow client**: the member does not drain its control channel (outbox growing) or
  never becomes ready. The server MUST NOT let it block the room: it MAY coalesce its
  outbox (latest `Timeline` / `QueueChanged` wins, then `Resync`), exclude it from the
  readiness set, or disconnect it.

Outside suspension, a member becoming unready MUST NOT pause the room (v0); it
catches up through the drift ladder or a local seek after rebuffering.

### 6.7 Reconnect and supersede

1. A connection can be half-dead (no FIN, no traffic). Implementations MUST design for
   connection replacement rather than detection.
2. A new connection presenting the credential for a live `client_id` in the room
   **supersedes** the old one. The server MUST close the old connection, keep the
   membership, and send `Welcome` with a full
   snapshot on the new connection.
3. Clients MUST keep their room state and continue local playback on the last
   timeline while reconnecting, and SHOULD reconnect with jittered exponential
   backoff.
4. Supersede MUST be bound to a resume credential. For QUIC, a client opts in by
   advertising `x.lmp.membership` in Hello and sending that extension as its next
   control frame with the same epoch and revision. The first payload byte is a
   bitmask. Bit 0 adds a 32-byte resume credential, and bit 1 adds a 32-byte room
   admission token. Fields occur in bit order. Reserved bits and trailing bytes
   are invalid.
5. On a fresh QUIC join the two peers derive the credential using the 1-RTT TLS
   exporter, label `EXPORTER-ListenMesh-v0-membership`, and the 16 client ID bytes
   as context. The accepted Welcome confirms the membership. A replacement
   presents that credential over its verified QUIC connection and retains it
   for subsequent replacements. Close the previous connection with QUIC
   application code 10 after authorization, then deliver a full Welcome to the
   replacement. Connection replacement leaves the membership revision and the
   other members' views undisturbed.
6. When configured, the room admission token is required to create a membership.
   A client with the matching resume credential can replace its existing
   connection. The reference client starts reconnecting after five seconds
   without a valid server message or matched probe reply at or above the
   highest observed epoch (§6.2).
7. When a valid admission request presents a resume credential for a membership
   that has ended, QUIC application close code 11 asks for a fresh join. The
   client uses the configured admission token and derives a new credential on
   the subsequent accepted connection.
8. Native QUIC application close code 12 signals a temporary admission rate
   limit. Reconnecting clients use the normal backoff.
9. Reliable controls are paced on the stream. If a replacement connection
   exceeds the retained membership's control budget, the server closes it
   with application code 13 and permits an authenticated rejoin.

Implementation: [#7](https://github.com/Infinifar/listenmesh/issues/7).
See [ADR-0009](adr/0009-quic-membership-credentials.md) for the QUIC credential
binding.

### 6.8 Server restart

1. Before a planned restart the server MUST stop accepting intents, persist room
   state, broadcast `ServerRestarting{retry_after_ms}`, and close connections with
   code 1012.
2. Clients MUST NOT tear down the room: they keep state, keep rendering on the last
   timeline (their local clock keeps the estimate valid for minutes thanks to skew
   extrapolation), and reconnect no earlier than `retry_after_ms` plus jitter.
3. After the restart, the room is restored with `epoch + 1` and members receive a full
   `Welcome` snapshot. Because the room-clock origin may have changed (§4.1), clients
   re-run the cold-start probe burst.

Implementation: [#9](https://github.com/Infinifar/listenmesh/issues/9).
The reference QUIC server maps 1012 to an application close code. See
[ADR-0010](adr/0010-planned-restart-checkpoints.md) for the planned restart
exchange. After a crash, the persistent server restores its last committed
snapshot under a new epoch and uses an envelope revision above the largest
revision it could have published before the crash. The restored queue and
timeline may reflect earlier revisions within the configured write-behind
bound. See [ADR-0011](adr/0011-write-behind-room-storage.md).

---

## 7. Media alignment algorithms

### 7.1 Drift control ladder

Let `e = local_pos − expected_pos` (ms), measured from the media clock (§7.2).

| Band | Action |
|---|---|
| `\|e\| < slew` | adjust the playback rate proportionally, bounded to **±0.5 %** |
| `slew ≤ \|e\| < seek` | keep slewing at the bound and count a **strike**; after **3 consecutive strikes**, hard seek |
| `\|e\| ≥ seek` | hard seek immediately |

Default thresholds (profile-dependent; implementations MAY tune them):

| Media | slew | seek |
|---|---|---|
| Audio | 12 ms | 220 ms |
| Video | 40 ms | 300 ms |

Strikes reset on any in-band measurement. A single outlier MUST NOT cause a seek in
the middle band. During group suspension, clients MUST leave seeking to the group
transition (§6.5). While a local correction seek is settling, the reference
controller suppresses further corrections until the media pipeline reports a
settled position or cancels the seek. See [`media-clock.md`](media-clock.md) §4.
Implementation:
[#3](https://github.com/Infinifar/listenmesh/issues/3).

### 7.2 Media clock

The rendered position MUST come from the audio device clock, not from the wall clock
or decoder progress: count frames consumed in the audio callback, subtract output
latency, map to the local monotonic clock. Device sample clocks drift 10–50 ppm
independently of the system clock, so this is **mandatory**. Corrections in the slew
band MUST be applied by asynchronous resampling (no dropped or duplicated frames, no
clicks). See [`media-clock.md`](media-clock.md). Implementation:
[#10](https://github.com/Infinifar/listenmesh/issues/10).

The reference demo uses callback timing and output latency compensation.
See the [M1](roadmap.md#m1--two-clients-one-room) and
[M2](roadmap.md#m2--media-clock) measurements required for acceptance.

### 7.3 Desync canary

The server SHOULD periodically (RECOMMENDED: every 30 s per room) ask a random member
for a drift report (via an `x.lmp.canary` extension in v0), and SHOULD aggregate all
`ReportDrift` values into a histogram metric of `local_pos_ms − expected_pos_ms`.
Reports are diagnostic: they MUST NOT change the timeline, and implausible values MUST
be discarded (§10).

The reference server chooses an established client that advertised `x.lmp.canary`
in `Hello`, while the active timeline is playing. The extension payload is one
four-byte little-endian sequence number. The client echoes it as `ReportDrift.seq`
using a recent device-clock sample from that timeline. The reference server
accepts one reply from the selected member within three seconds. It checks the
active timeline, the plausible position window and the error magnitude before
recording the sample. The room median uses the latest sample from each recent
responder, with at least three distinct clients. See
[the measurements](media-clock.md#7-desync-canary-and-acceptance)
and [#11](https://github.com/Infinifar/listenmesh/issues/11).

---

## 8. Precision targets

These are normative acceptance criteria for a conforming implementation pair (client +
server). They are **targets**, not measured results.

| Metric | Target |
|---|---|
| Steady-state end-to-end skew | < 15 ms (P95) |
| Cold-start convergence | < 3 s (10 probes at 10 Hz, then drop to 1 Hz) |
| Correction artefact | inaudible; rate delta ≤ 0.5 %, no clicks |
| Control-plane intent latency | < 50 ms (P99, same region) |
| Capacity per node | ≥ 5 000 rooms, ≥ 200 members/room |
| Probe overhead | ≤ 1 datagram/s/client steady state, adaptive up to 10 Hz on jitter |

"End-to-end skew" is the difference between the acoustic output positions of any two
members, measured over steady-state playback. Path asymmetry (`(fwd − back)/2`) is not
observable by two-way probing and is part of this budget.

---

## 9. Versioning and evolution

1. **Wire version.** `Envelope.ver` identifies the wire format. `0` is the draft; it
   MAY change incompatibly at any time before `1`. From `1` on, the wire format of a
   version never changes.
2. **Negotiation.** Clients advertise `caps.versions = {min, max}`; the server picks
   the highest common version and uses it for every envelope it sends. If there is
   none, it closes the connection. (Within v0, only `0` exists.)
3. **Compatible changes within a version** (no bump): new extensions; new values
   inside opaque fields; tightening SHOULD into MUST where all known implementations
   already comply.
4. **Changes that require a new version**: adding, removing, reordering or retyping
   fields; adding enum variants to core types; changing semantics of an existing field.
   Because postcard is positional, these are always wire-breaking.
5. **Post-1.0 policy.** No breaking changes to version `1`. New versions are additive:
   a server SHOULD support at least the two most recent versions.
6. **Extension promotion.** An extension proven in at least two independent
   implementations MAY be promoted into the core set in a new version, via an ADR.
7. Any wire change MUST update the golden vectors and this document in the same
   change. CI checks the layout, the reference validation digest and existing
   envelope and QUIC vector differences against the base revision. See the
   [conformance guide](../crates/lmp-conformance/README.md) for regeneration and
   verification.

---

## 10. Security considerations

See [`threat-model.md`](threat-model.md) for the full analysis. Summary of the
normative requirements in v0:

1. **Room hijack.** Supersede (§6.7) and reclaim (§3.5) MUST be bound to a resume
   credential once defined; servers MUST enforce authority rules (§3.3).
2. **Sybil joins.** Servers SHOULD require a join token per room, MUST cap members
   per room, and SHOULD rate-limit joins per source.
3. **Drift-report poisoning.** `ReportDrift` is diagnostic only (§7.3); servers MUST
   bound and rate-limit reports and SHOULD aggregate robustly.
4. **Probe amplification.** Replies MUST NOT be meaningfully larger than requests and
   MUST be rate-limited (§4.2).
5. **Malicious server.** A server controls the room clock. Clients SHOULD bound
   accepted skew (RECOMMENDED: |skew| ≤ 500 ppm) and rate (`SetRate` within
   [0.25×, 4×]) and SHOULD surface violations.
6. **Transport security.** QUIC and WebTransport are always encrypted. WebSocket
   bindings MUST use TLS (`wss://`) outside of local development.
7. **Privacy.** `Content` may reveal listening habits; servers SHOULD NOT log content
   references beyond what operation requires.

Implementation: [#16](https://github.com/Infinifar/listenmesh/issues/16).

---

## 11. Pitfalls (informative)

The [original design study](archive/prior-art.md) informed these recommendations.

- Never trust client-reported duration; treat it as a hint and never clamp.
- Never require a specific track-id format; ids are opaque bytes.
- Never let wall-clock time into the timeline; monotonic only.
- Never seek individual clients during a group transition.
- Never emit a "current position" as authoritative state.
- Never join a room without a full snapshot.
- Semi-dead sockets exist; design for connection replacement.
- Distinguish "buffering" (group should wait) from "slow client" (downsample/kick).
