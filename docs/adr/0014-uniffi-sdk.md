# ADR-0014 — Generate Swift and Kotlin bindings with UniFFI

Status: Proposed

## Context

The M4 SDK needs typed access to LMP messages, the clock estimator and the
playback algorithms. Rust users and foreign callers need the same wire codec
and timing behavior. Swift and Kotlin each need bindings that match the native
library they load.

## Decision

Add a separate `lmp-ffi` crate with UniFFI procedural macros. Refer to the
`lmp-core` records and enums through UniFFI remote types. Export concrete
client and server envelopes and map the primitive clock and position newtypes
to unsigned integers. Represent each 16-byte client identifier as an immutable
value with byte conversion helpers. Expose synchronized objects for room-clock
estimation and local drift correction.

Generate Swift and Kotlin from the metadata embedded in the built library.
Build the binding generator with the same UniFFI version. Exercise both
bindings against the existing conformance vectors and timing test cases.

## Consequences

Consumers link a native library for their target and compile its generated
sources with their language toolchain. The crate models protocol messages and
timing. The application supplies transport, media decoding and output. Core
Rust callers build without UniFFI.
