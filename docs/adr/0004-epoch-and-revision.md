# ADR-0004: Track authority with epochs and state changes with revisions

Status: Proposed

## Context

A client can receive delayed state after an authority transfer or rejoin after
a server restart. It needs to distinguish obsolete authority from a stale
update issued under the current authority.

## Decision

The server maintains `epoch` and `rev`. Advance the epoch on each transfer of
authority, restart, or room migration. Advance the revision on session state
changes and preserve it across epoch changes. Send both values in each
envelope.

Discard messages from older epochs, including when an older epoch arrives on
a new connection. Within an epoch, ignore timeline and queue updates older
than the respective state already applied. Send a full snapshot on join and
use `Resync` when the server cannot guarantee that a member's state is current.

## Consequences

Late messages cannot roll the room back to prior authority. The server must
produce a consistent snapshot at a single revision and retain ordering
counters when restoring room state. See
[protocol §3.4](../protocol.md#34-host-failover),
[protocol §6.1](../protocol.md#61-join-and-snapshot), and
[protocol §6.2](../protocol.md#62-epoch-and-revision).
