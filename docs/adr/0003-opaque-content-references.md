# ADR-0003: Keep content references opaque

Status: Proposed

## Context

Providers and local catalogs use different identifiers. Metadata can also
report a different duration from the decoder's actual media length.

## Decision

Identify a content item by `provider` and `id`. The protocol compares these
fields byte for byte and leaves interpretation to the client integration. An
optional fingerprint helps clients match local copies. Avoid putting access
tokens or DRM data in references, which are shared as room metadata.

Treat `duration_hint` as advisory. The timeline never clamps positions to
that hint. The media signals end of track through decoder end of stream.

## Consequences

The server can manage the queue and timeline without access to the media.
Clients are responsible for resolving references and obtaining playable copies.
See [protocol §5.6](../protocol.md#56-common-types) and
[protocol §6.4](../protocol.md#64-timeline-derivation).
