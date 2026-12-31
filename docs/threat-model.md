# Threat model

This draft covers the LMP protocol and the reference server and client.
[Issue #16](https://github.com/Infinifar/listenmesh/issues/16) records the original mitigations.
Normative requirements are in [`protocol.md` §10](protocol.md#10-security-considerations).

## Assets

| Asset | Why it matters |
|---|---|
| Room authority (host role) | Controls what and when everyone hears. |
| Timeline integrity | Wrong timelines desynchronize or disrupt the room. |
| Membership | Who can hear and see the room; member caps protect capacity. |
| Room clock | All alignment depends on it. |
| Server capacity | Thousands of rooms per node share CPU, memory, bandwidth. |
| Listening data (`Content`) | Reveals user habits. |

## Actors

- **Outsider**: can reach the server, not a member.
- **Malicious member**: joined legitimately (or via a leaked link).
- **Compromised / malicious server operator**.
- **On-path attacker**: mitigated by mandatory encryption (QUIC/TLS) — out of scope
  beyond requiring it.

## Threats

| ID | Threat | Vector | Mitigation | Evidence |
|---|---|---|---|---|
| T1 | **Room hijack via supersede** | A peer claims someone else's `client_id`. | Require the original resume credential before replacing a live connection. | [QUIC tests](../crates/lmp-cli/tests/quic_room.rs) |
| T2 | **Host takeover via reclaim** | A peer claims to be a former host. | Require an authenticated reconnect and an unexpired ten-minute grant. Consume the grant on election or reclaim. | [Room tests](../crates/lmp-server/src/room.rs) |
| T3 | **Unauthorized intents** | Non-host member sends `Intent`. | Accept control of the timeline from the current host at the current epoch. | [Room authority tests](../crates/lmp-server/tests/room.rs) |
| T4 | **Sybil joins** | A source tries to fill the room or win an election with fresh identities. | Optional room token, member cap, admission budgets per validated IP and identity, and a two-second deputy tenure. Established members need matching credentials before they can use the separate resume allowance. | [Admission tests](../crates/lmp-server/src/limits.rs) · [Room tests](../crates/lmp-server/src/room.rs) |
| T5 | **Drift-report poisoning** | A member submits misleading telemetry. | One matching reply per 30-second room canary, plausible position and error bounds, and a median across distinct recent responders. Reports are purely diagnostic. | [Drift tests](../crates/lmp-server/src/drift.rs) |
| T6 | **Probe amplification / flooding** | A peer sends many small requests. | Native QUIC replies fit within the request datagram. Accepted probes are paced within the connection's negotiated rate, capped at 10 Hz. | [Padding tests](../crates/lmp-quic/src/probe.rs) · [Room tests](../crates/lmp-server/src/room.rs) |
| T7 | **Intent / queue flooding** | A member sends high-rate control updates. | Bound reliable traffic per connection and member. Carry the member budget through authenticated replacement and bound the actor inbox. | [Room tests](../crates/lmp-server/src/room.rs) |
| T8 | **Slow-consumer memory exhaustion** | A member stops reading. | Bound outboxes, coalesce queued updates to a snapshot, and time out blocked QUIC writes. | [Outbox tests](../crates/lmp-server/tests/room.rs) |
| T9 | **Oversized messages / decoder abuse** | A peer sends huge or malformed envelopes. | Limit envelopes to 256 KiB and check framing and decoding before use. | [Codec](../crates/lmp-core/src/codec.rs) |
| T10 | **Clock poisoning by the server** | A server reports an unstable clock or an unsafe timeline rate. | Limit applied skew to ±500 ppm. Accept rates of zero or 0.25× through 4× and report safeguards in the client. | [Clock tests](../crates/lmp-core/src/clock/tests.rs) · [Session tests](../crates/lmp-client/tests/client_session.rs) |
| T11 | **Stale-authority replay** | Late state arrives from a previous epoch. | Keep the newest epoch and discard earlier envelopes, including across reconnect. | [Session tests](../crates/lmp-client/tests/client_session.rs) |
| T12 | **Privacy leak through content references** | Room metadata reveals listening habits. | Use opaque content IDs and limit server logs to operational data. Operators can read room metadata and clients can see the room's content references. | [ADR-0003](adr/0003-opaque-content-references.md) |
| T13 | **Malicious extension payloads** | A peer sends malformed vendor data. | Ignore unknown extensions and validate the payloads of the recognized binding and canary extensions. | [QUIC membership codec](../crates/lmp-quic/src/membership.rs) · [Core codec](../crates/lmp-core/src/codec.rs) |

The native server allows 32 fresh admission attempts per IP in a burst and
refills eight per second. The separate, credential-verified resume budget
allows a burst of 200 with 32 per second thereafter. Each admitted identity
has a burst of four and a refill of one per second. Reliable controls have a
burst of 32 and a refill of 16 per second.

## Accepted risks (v0)

- A server operator can read room metadata and disrupt rooms it hosts.
- For private rooms on a shared node, configure the
  [room token list](../crates/lmp-cli/README.md#share-rooms-with-mobile-and-web-clients).
  A single node-wide token grants fresh admission to every room the node serves.
  Rotation alone leaves existing members' resume credentials valid.
  Correct wrong-owner responses for protected rooms require each node to
  have the complete list. Exposure of one node can therefore disclose fresh
  admission credentials for rooms on every node in the catalog. Separate
  trust domains need separate catalogs and credentials.
- A room without an admission token is open to peers who can reach it. Peers
  behind one NAT share source budgets. A leaked token and several independent
  identities can still affect admission capacity and reported telemetry.
- Static network path asymmetry causes an unavoidable offset error (not an attack).
