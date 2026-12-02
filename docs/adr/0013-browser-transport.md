# ADR-0013: Bind browser peers through WebTransport or WebSocket

Status: Proposed

## Context

Browsers need a standard secure transport for the control-only profile. Some
clients cannot reach a UDP listener. The same ordered room state must support
either browser path. See [#14](https://github.com/Infinifar/listenmesh/issues/14).

## Decision

Serve WebTransport over HTTP/3 using `web-transport-quinn` and WebSocket over
TLS using `tokio-tungstenite` and `tokio-rustls`. Use rustls with its ring
provider on both. Bind UDP and TCP on the same port. The path selects the room.
Require the configured origin before accepting either session. Keep the
transport adapters outside the room state machine.

Browser clients attempt WebTransport with unreliable datagrams enabled first.
They fall back to WebSocket if the transport could not be opened, before
sending the LMP join. Use QUIC-varint frames on the WebTransport control stream
and one envelope per binary WebSocket message. Advertise the selected probe
channel in `Hello` and cap probes under the same connection budget as native
QUIC. Treat stream samples as lower quality because they can wait behind
retransmissions and other control messages. Use application close code 1012
for planned restarts on both bindings.

## Consequences

The browser and server require trusted TLS certificates and a matching caller
origin. A browser can reach the TCP listener when HTTP/3 is unavailable. Its
clock fit has lower confidence on busy streams. The browser acceptance test
measures the two rendered outputs and reports the actual channel in use.
