# ADR-0005: Use monotonic clocks for probes and playback scheduling

Status: Proposed

## Context

Wall-clock adjustments can skip or repeat times. Different devices also have
different clock origins and rates. Both affect scheduled playback if clients
treat timestamps as directly comparable.

## Decision

Use local monotonic nanoseconds for client observations and the server's
monotonic nanoseconds for room time. Estimate offset and skew from the
four-timestamp exchange and use the mapping for playback scheduling. Keep
wall-clock time off the timeline and probe paths.

The room clock is guaranteed continuous within a connection. A change of
authority on that connection preserves the clock mapping. On a new
connection, clear the estimate, run the initial probe burst, and use the new
`Welcome` snapshot instead of carrying over room-clock timestamps.

## Consequences

Wall-clock corrections cannot step playback. A client must establish its
room-clock mapping on each connection, and static network path asymmetry can
still bias the offset estimate. See
[protocol §4](../protocol.md#4-clock-layer-l1) and
[clock sync §6](../clock-sync.md#6-resets).
