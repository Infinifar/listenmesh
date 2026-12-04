# ADR-0007: Use Quinn and Tokio for native room transport

Status: Proposed

## Context

The reference room and client session exchange encoded envelopes in memory.
The LAN demo needs ordered control traffic and clock probes whose timing does
not depend on reliable stream retransmission.

## Decision

Use Quinn with its Tokio runtime and rustls ring backend. Use ALPN `lmp/0.1`.
The LAN demo binds a UDP endpoint to one room. Sharded endpoints select room
actors using [ADR-0012](0012-native-room-shards.md). The client opens one
bidirectional control stream and writes its length-prefixed `Hello` first.
Clock probes and replies use QUIC datagrams. A padded request provides a
byte budget for its reply. Require TLS certificate and name validation
against an explicitly configured trust root for the LAN demo.

Keep the room state under one owner with bounded queues. Keep control reads
and writes outside the room owner so a blocked connection cannot stall the
room. Capture probe receive and transmit timestamps on the same monotonic
room clock. Keep Tokio and Quinn outside the protocol core.

A sharded node can set its UDP socket receive buffer before binding the
listener. It reports the installed buffer size because the operating system
controls the limit and its accounting.

## Consequences

The demo needs a reachable UDP endpoint and a trusted copy of its certificate.
The transport negotiates encryption while room authorization and recovery
remain governed by [protocol §§3 and 6](../protocol.md#3-roles-and-authority).
Supporting multiple rooms per endpoint will require a binding-level room
selector. See [protocol §2.2](../protocol.md#22-transport-bindings-l0).
