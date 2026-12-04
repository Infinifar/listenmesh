# ADR-0008: Schedule local WAV audio at device presentation time

Status: Proposed

## Context

The control-only LAN demo needs to drive real audio across different device
sample rates and account for their independent sample clocks.

## Decision

Preload 16-bit PCM WAV with Hound and use the SHA-256 file digest as the track
fingerprint. Keep the audio and device stream in the CLI. Give the callback an
immutable view of the client's active and pending timelines and clock estimate.
Map CPAL's predicted output time to this clock and switch timelines at the output
frame where a transition is due.

Use rubato's asynchronous sinc resampler with preallocated buffers. Track the
source position covered by the callback's output to apply bounded slew and
local hard seeks. Use triple buffers to pass the latest schedule and playback
measurement between the callback and control loop. Preloaded matching audio can
acknowledge a group seek as soon as the target is active and within its buffer.

## Consequences

Native output requires the platform's audio backend. Each listener supplies an
identical WAV. CPAL's reported times provide the initial scheduling estimate.
M2 measures and calibrates the remaining latency of each physical output path.
