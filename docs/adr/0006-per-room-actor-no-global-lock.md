# ADR-0006: Give each room a single state owner

Status: Proposed

## Context

Room updates must have a single order. Contention or a stalled client in one
room should not delay control messages in other rooms or let memory grow
without bound.

## Decision

Use one actor per room to order state changes and assign revisions. Give each
actor a bounded inbox and each connection a bounded outbox. Keep locks shared
across rooms off the message path. Encode common broadcasts once with
`lmp_core::codec::encode_shared` and share the resulting `Arc<[u8]>` among
recipients.

Apply backpressure when the inbox is full. For a slow recipient, coalesce
replaceable updates and send a fresh snapshot when needed, or disconnect the
recipient if its state cannot be kept current within the queue bound.

## Consequences

The room actor can build snapshots from its own ordered state, and slow
consumers cannot grow queues indefinitely. The runtime must define queue
capacities and overflow policy and verify them under load. See
[protocol §6.1](../protocol.md#61-join-and-snapshot),
[protocol §6.6](../protocol.md#66-readiness-buffering-and-slow-clients), and
[issue #12](https://github.com/Infinifar/listenmesh/issues/12).
