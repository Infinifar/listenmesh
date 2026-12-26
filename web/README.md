# Browser room demo

Build the CLI from the workspace root with `cargo build --locked -p lmp-cli`.
Serve this directory as a static site on an HTTPS origin, or use loopback HTTP
for local development.

```sh
python3 -m http.server 8080 --bind 127.0.0.1 --directory web
```

Start the room server with a certificate chain and key in PEM format. Use a
certificate the browsers trust for the hostname they enter. Set the allowed
origin to the actual page origin, including any nondefault port and with no
trailing slash.

```sh
./target/debug/lmp serve-web 0.0.0.0:4433 demo http://127.0.0.1:8080 \
  ./room-chain.pem ./room-key.pem --state-dir ./room-browser-state
```

Allow UDP and TCP on the published port for both transports. Use `--ws-only`
to serve the TCP listener alone. The page shows the transport the browser
selected. Open the page on each client. Enter the server's HTTPS origin and
the room name. If the room server uses `--join-token-file`, select a private
copy of that 32-byte file before joining.

- For local files, load the same audio file in both browsers and queue it once.
  Each player checks the SHA-256 fingerprint before playback.
- For [OpenSubsonic or Navidrome](../docs/opensubsonic.md), use the same library
  alias and separate API keys. The host enters a song ID, loads the song and
  adds it to the queue. Listeners leave the ID blank and click **Load song**.
  Each device starts buffering the song with its own credentials. Click
  **Load song** once per device to authorize playback for this library.

Check the ready count, then use the host's controls. To add another remote
track, enter its ID and click **Queue another song**. Both browsers prepare
the next entry while playback continues. **Next** removes the current entry.
For remote tracks the host advances the queue at the end of the song.
**Set speed** works during playback. Local Web Audio playback changes pitch
with speed. Remote tracks use the browser's native media decoder.

Serve the complete `web/` directory at a dedicated scope. The demo registers
[`stream-worker.mjs`](stream-worker.mjs) when you load a remote song. It handles
only tab-specific audio URLs and never stores music credentials. Use HTTPS
or loopback HTTP and serve `.mjs` as JavaScript. Without worker support,
transferable streams or a known byte count, the demo displays **Downloaded**
and uses the complete song. See [streaming requirements](../docs/opensubsonic.md#browser-playback).

The audio player slews by up to ±0.005× from the room rate. It seeks after
three consecutive errors from 12 ms to below 220 ms, or one error of at least
220 ms. A sample below 12 ms clears the strike count.

`serve-web` gives browsers their own persistent single-room listener. Its two
transports share the room timeline, queue and membership. During a planned
restart of that listener, use the same port and state directory. A browser
document in the room can reconnect with its existing member ID and secret.

For multi-room WSS, use [serve-node](../crates/lmp-cli/README.md) and
the [optional listener discovery policy](../docs/room-discovery.md).
Applications can restrict failover to the same owner and a short list
of trusted origins. The single-address demo needs no discovery service.

## Loopback verification

The browser test launches Chromium, generates an isolated TLS identity and
tests both transports in one room. The Linux CI jobs run these protocol checks
with the runner's Chrome and the locked Playwright dependency. The test runs the
WebSocket client through a TCP-only local forwarder, checks restart code 1012
and confirms both members can rejoin through WebSocket. It also checks
WebSocket recovery from a dropped and a silent TCP link. A separate case
drops only a playing guest's UDP path and checks that it recovers the same
membership and timeline over WebSocket within 10 seconds while the host
stays connected.

The default test also runs two browsers against a local OpenSubsonic fixture.
It withholds the last 32 seconds of a 40-second WAV until both browsers
play, seek and change speed. It checks separate credentials, prefetching,
reuse on skip and automatic queue advancement. Python 3 generates the WAVs.

`--audio` uses the demo page in two Chromium processes and records their
outputs in one stereo PipeWire capture. It checks late join, pause and resume,
and seek. Use `--audio-fallback` to include the live UDP loss during playback
and check continuity with the fixture's reference tone. Both audio modes
require PipeWire's PulseAudio server, `pactl`, `parec` and Python 3. The test
removes its temporary audio sinks after capture.

```sh
CHROME_BIN=/usr/bin/google-chrome-stable bash tools/test_web_browser.sh --audio
```

For two-device acceptance, run the static site on an HTTPS origin reachable by
both devices and start the room with `--ws-only`. Use the same fixture and
two-channel recorder procedure as the
[native LAN acceptance test](../crates/lmp-cli/README.md#measure-two-machines-on-a-lan).
Start the guest during playback. Record a pause, resume and a seek. Compare the
expected markers with `tools/m1_audio.py compare` and require maximum absolute
skew below 50 ms, including the first paired markers after each transition.
