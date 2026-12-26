# ADR-0015 — Share room behavior across native player adapters

Status: Proposed

## Context

A player integration needs one source of room time, one owner of reconnection
and a local way to resolve the same queue entry on each device. Maintaining
separate timing implementations per platform makes recovery difficult to test.

## Decision

Keep membership, scheduling, drift and readiness in Rust. Use UniFFI callbacks
for the binary WebSocket and player. A connection number identifies a socket,
a generation identifies a decoder operation, and a queue entry ID distinguishes
consecutive occurrences of one track. Applications serialize events on the
playback looper or main actor.

Provide Android and iOS connectors using OkHttp and URLSession, and adapters
for MediaPlayer, ExoPlayer and AVPlayer. A versioned invitation encodes the
room ID and public service and library aliases. The app checks both aliases
against trusted local configuration before joining. Neither a media URL nor
an admission credential can be supplied by an invitation.

## Consequences

The v0 wire format and server remain unchanged. A custom transport or player
can be substituted independently. The app must handle audio focus, authorize
media access, and calibrate output delay where necessary. Matching aliases
cannot establish that two users have the same recording. Playback position
tests cannot establish physical output synchronization.
