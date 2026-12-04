# lmp-core

`lmp-core` implements wire version 0 of the
[ListenMesh Protocol draft](https://github.com/Infinifar/listenmesh/blob/v0.1.0/docs/protocol.md).
It provides typed messages, a canonical envelope codec, room-clock estimation,
timeline projection and drift correction. Applications supply transport and
media output.

## Add the dependency

Use Rust 1.88 or later. Add the published
[`lmp-core` 0.1.0](https://crates.io/crates/lmp-core/0.1.0) crate to your project.

```sh
cargo add lmp-core@0.1.0
```

## Encode and decode an envelope

```rust
use lmp_core::codec;
use lmp_core::message::{ClientEnvelope, ClientMessage, Probe};
use lmp_core::time::{Epoch, Rev};

fn main() -> Result<(), codec::CodecError> {
    let probe = Probe { seq: 1, t0: 1_000_000_007 };
    let sent = ClientEnvelope::new(Epoch(3), Rev(5), ClientMessage::Probe(probe));
    let bytes = codec::encode(&sent)?;
    let received: ClientEnvelope = codec::decode(&bytes)?;
    assert_eq!(received, sent);
    Ok(())
}
```

## Connect the codec and playback clock

1. Send the bytes from `codec::encode` in your transport's control frames.
   On receive, pass one complete envelope payload to `codec::decode` as a
   `ClientEnvelope` or `ServerEnvelope` according to the sender.
2. Timestamp probe sends and replies with the same `MonotonicClock`.
   Feed matched four-timestamp samples to `ClockEstimator` and use the
   resulting estimate to map local time to room time.
3. Pass the current timeline and room time to `timeline::position_at`.
   Feed the expected position and the measured output position at the same
   instant to `DriftController::update`. Apply the returned correction in
   your player and call `finish_seek` when a corrective seek settles.

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
at your option.
