# lmp-core

`lmp-core` implements wire version 0 of the [ListenMesh Protocol draft](https://github.com/Infinifar/listenmesh/blob/main/docs/protocol.md).
It provides typed messages, a canonical envelope codec, room-clock estimation,
timeline projection and drift correction. Applications supply transport and
media output.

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

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
at your option.
