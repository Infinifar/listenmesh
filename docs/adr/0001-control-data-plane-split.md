# ADR-0001: Separate playback control from media delivery

Status: Proposed

## Context

Room members can have different ways to obtain the same track. Requiring the
room server to fetch or relay media would tie the protocol to particular
providers, codecs, and access policies.

## Decision

Keep the clock, room state, queue and playback timeline in the control plane.
Offer two profiles:

- In `control-only`, the default profile, each client obtains and decodes its
  own copy of the referenced media.
- In `control+relay`, a self-hosted relay supplies timestamped encoded chunks.
  Each chunk's first frame is scheduled against the room clock.

Both profiles use the same room clock and authority rules. Media acquisition,
decoding, and licensing remain the responsibility of the media integration.

## Consequences

The M1 demo can synchronize copies of a local file without uploading them. A
relay can be added separately and must manage its own buffering and delivery.
See [protocol §1.1](../protocol.md#11-purpose),
[protocol §5.6](../protocol.md#56-common-types), and
[media clock §5](../media-clock.md#5-control-only-vs-relay-profile).
