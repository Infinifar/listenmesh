# ADR-0002: Synchronize the clock and schedule playback intents

Status: Proposed

## Context

A reported position describes the playhead at an earlier instant. Applying it
when it arrives makes playback timing depend on delivery latency, which differs
between room members.

## Decision

Each client maps its monotonic clock to the server's room clock. The server
orders authorized intents and publishes a timeline anchored at
`base_host_time` and `base_pos_ms`, with a fixed-point playback rate. Clients
derive the expected position locally and arm future transitions at the mapped
local time. The server assigns an effective time when an intent has no usable
schedule.

## Consequences

One timeline drives playback between state changes and gives a late joiner a
position from the room snapshot. Accuracy depends on the clock estimate and
the client's media output, so the client measures and corrects drift locally.
See [protocol §6.3](../protocol.md#63-intents-and-at_host_time),
[protocol §6.4](../protocol.md#64-timeline-derivation), and
[protocol §7](../protocol.md#7-media-alignment-algorithms).
