# lmp-conformance

## Validate a codec

The [wire vectors](vectors/v0.hex) contain a case name and hex envelope per line.
A name starts with `client.` for client-to-server or `server.` for server-to-client.
The bytes are the canonical envelope before transport framing. The companion
[descriptions](vectors/v0.json) give the decoded value for each accepted case and
the required error for each rejected case. Use all three checks for a codec.

1. Encode every value in `accepted` and compare the complete byte sequence.
2. Decode its bytes and compare the complete envelope, including version, epoch
   and revision.
3. Decode the `rejected` cases and check that each fails for its named reason.

The [wire layout](vectors/v0.schema.json) lists struct fields and enum variants in
wire order. It also records a digest of the reference codec's validation rules
for CI. Enum indices start at zero. JSON uses a string for a unit variant and
a one-entry object for a variant with a payload. Byte arrays use lists of
numbers. `null` represents an absent optional value. Integers above
`2^53 − 1` use base-10 strings to preserve their exact value in JSON, including
`u64::MAX`. Refer to the [canonical encoding](../../docs/protocol.md#52-canonical-encoding)
for the binary representation and validation rules.

The standalone Python codec runs using only the standard library and these
repository files. Run the example from the workspace root.

```sh
python3 -B crates/lmp-conformance/validate.py
cargo test --locked -p lmp-conformance --test wire
```

For an intentional wire change, add or update the cases in `tests/wire.rs`,
regenerate the hex, JSON descriptions and layout, and update the protocol spec.
The CI guard compares the generated layout, reference validation digest and
existing cases to the base revision. It permits coverage additions that
preserve those contracts.

```sh
LMP_BLESS=1 cargo test --locked -p lmp-conformance --test wire
```

## Run the interoperability scenarios

On a Unix host, build the reference processes and runner from the workspace root.

```sh
cargo build --locked -p lmp-cli -p lmp-conformance
target/debug/lmp-conformance target/debug/lmp target/debug/lmp
```

The runner starts real processes and exchanges QUIC frames over loopback. It
checks a late join and a group seek held until the last peer is ready. A second
room isolates election of a buffered deputy after 30 seconds of host silence,
rejection of an intent from the previous epoch, and a planned restart with
code 1012. The rejoined client follows a new seek after restart. The runner
uses temporary room storage and exercises the client's playhead without an
audio device.

Supply a candidate server or client executable in the corresponding position.
An implementation can provide an executable adapter for the following process
interface. Flush each stdout line as it becomes available. Prefer `exec` in a
wrapper so the program receives the runner's signals directly. The room, TLS
name, paths and address are supplied by the runner.

```text
server serve BIND ROOM TLS_NAME CERT_DER --join-token-file TOKEN --state-dir STATE
client join ADDRESS ROOM TLS_NAME CERT_DER --join-token-file TOKEN
```

- The server binds the requested UDP address, writes its DER certificate at the
  given path and prints `listening=ADDRESS`. On `SIGTERM` it drains the room and
  exits successfully. The second invocation receives the original address and
  storage path. Enable authenticated membership, `x.lmp.resync` and acceptance
  of the test peers' queue suggestions.
- The listening client prints `joined=ROOM members=2 host=false` on admission,
  `position_ms=POSITION members=COUNT track="TRACK" host=false` while tracking the
  room, `seek_ready_target_ms=90500 ready=true` when it reports readiness for
  the scripted seek, and `reconnected=ROOM members=COUNT` after recovering its
  connection. It remains in the room during the scenario.

Keep the reference implementation in the other position for one-sided
interoperability checks. The runner also connects two controlled peers so it can
verify the server's wire output and the client membership seen by the room.

Licensed under either of MIT or Apache-2.0 at your option.
