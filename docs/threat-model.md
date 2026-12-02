# Threat model

Scope: the LMP protocol and the reference server/client. Status: **draft (M0)**;
mitigations are tracked in [#16](https://github.com/Infinifar/listenmesh/issues/16).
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

| ID | Threat | Vector | Mitigation (planned) | Status |
|---|---|---|---|---|
| T1 | **Room hijack via supersede** | Attacker sends `Hello` with a victim's `client_id`; supersede (§6.7) closes the victim and inherits membership/host. | Require the original per-membership resume credential for replacement. | QUIC implemented and tested |
| T2 | **Host takeover via reclaim** | Attacker claims to be the former host within the reclaim window. | Same credential as T1; reclaim window bounded; room policy may disable reclaim. | Open (#16) |
| T3 | **Unauthorized intents** | Non-host member sends `Intent`. | Server enforces authority rules (§3.3); intents from non-hosts ignored. | Specified |
| T4 | **Sybil joins** | Many fake members to exhaust capacity, win deputy election (lowest RTT) or flood. | Join tokens per room, member caps and per-source join rate limits. Deputy eligibility requires readiness and minimum tenure. | Room tokens and member caps implemented. Rate limiting and election hardening are open (#16). |
| T5 | **Drift-report poisoning** | Members send fake `ReportDrift` to distort metrics or trigger operator action. | Reports are diagnostic only (never change the timeline); plausibility bounds; per-client rate limits; robust aggregation (median / trimmed). | Partially specified |
| T6 | **Probe amplification / flooding** | Spoofed or high-rate probes. | QUIC address validation; reply ≤ request + 16 bytes; per-connection rate limit (10 Hz). | Specified |
| T7 | **Intent / queue flooding** | High-rate `Intent` or `Suggest`. | Per-member rate limits; bounded room inbox (ADR-0006) with backpressure. | Open (#12, #16) |
| T8 | **Slow-consumer memory exhaustion** | Member stops reading. | Bounded per-connection outbox; coalescing then `Resync` or disconnect (§6.6). | Specified |
| T9 | **Oversized messages / decoder abuse** | Huge or malformed envelopes. | 256 KiB cap; strict decoding; fuzz-style property test (`decode_never_panics`). | Implemented (M0) |
| T10 | **Clock poisoning by the server** | Server reports a manipulated room clock or extreme `SetRate`. | Client bounds on skew (≤ 500 ppm) and rate ([0.25×, 4×]); violations surfaced. A malicious server can always disrupt its own rooms — accepted risk. | Partially specified |
| T11 | **Stale-authority replay** | Delayed messages from an old host/epoch applied after failover. | Epoch discard (ADR-0004). | Specified |
| T12 | **Privacy leak through content references** | Server logs reveal habits; extension payloads leak data. | Minimal logging guidance; content ids are opaque (no URLs/tokens); DRM data forbidden in `Content` (ADR-0003). | Specified |
| T13 | **Malicious extension payloads** | Crafted payloads exploit vendor extension parsers. | Extensions are ignorable; implementations must treat payloads as untrusted. | Guidance |

## Accepted risks (v0)

- A server operator can read room metadata and disrupt rooms it hosts.
- Without credentials (#16), rooms must be treated as trusted environments.
- Static network path asymmetry causes an unavoidable offset error (not an attack).
