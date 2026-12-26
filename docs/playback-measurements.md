# Playback timing on a shared PipeWire clock

On 2026-12-26 from 18:31 to 19:04 UTC, two players on one Rocky Linux 9.8 host
sent audio to separate mono sinks mapped to the left and right channels of
a 48 kHz, 16-bit PipeWire recording. All room traffic used loopback.
The two audio outputs shared one digital clock. Independent device clocks,
wired analog output, audible artifacts and mobile hardware remain untested.

## Native QUIC

The release build used `5deb79b`, Rust 1.100.1, PipeWire 1.4.9 and
WirePlumber 0.5.12. M1 and M2 ran concurrently in isolated graphs. In each,
two CLI clients used the same coded WAV and zero output calibration offsets.
Real-time scheduling was unavailable.

| Run | Shared markers | Maximum absolute skew | P95 absolute skew |
|---|---:|---:|---:|
| M1, 625 seconds with late join, pause, resume and seek | 613/613 | 0.562 ms | 0.062 ms |
| M2, 30 minutes of steady playback | 1,800/1,800 | 0.333 ms | 0.062 ms |

The M1 guest joined 6.20 seconds after the host. The first shared markers
after join, resume and seek were 6, 22 and 90. Guest onset minus host onset
was +0.562, −0.021 and −0.042 ms, respectively. Both channels paused for
5.999 seconds. Within the three continuous playback ranges the longest
low-level interval was 0.375 ms.

In M2, markers 41–1840 covered the steady window. All 60 canary samples
were below 15 ms. Each player's rate correction stayed between −416 and
+833 ppm. Both channels had a longest low-level interval of 0.375 ms.
Neither player reported an output underrun in either run.

## Chromium fallback

The browser test used Chrome for Testing 158.0.8127.107 and Node 26.13.1.
The host stayed on WebSocket while the guest lost its WebTransport UDP
path during playback. The original test first stopped on `EADDRINUSE`
when the TCP relay's chosen port was busy on UDP. A clean rerun passed.
The relay in `57a0485` retries on another port. In a separate run, a
test hook occupied UDP 40535 after TCP 40535 started listening. The relay
received the real bind error, freed the listener and reopened both sockets
on 38183. Each successful run paired all 24 expected audio markers.

| Audio run | Return to WebSocket | Maximum absolute skew | P95 absolute skew |
|---|---:|---:|---:|
| Original test, rerun | 7.791 s | 7.312 ms | 7.271 ms |
| Revised test | 7.799 s | 7.396 ms | 7.125 ms |
| Revised test with occupied UDP port | 7.793 s | 7.312 ms | 7.062 ms |

The longest low-level interval across fallback was 0.375 ms. Return
time measures transport recovery while the local audio keeps playing.

## Android streaming over WSS

On the same host, API 23 MediaPlayer and API 35 Media3 emulators used
different accounts on a private Navidrome 0.65.0 instance. With the minified
AAR from `57a0485`, both reported 10,525 ms on the shared pause after a
joint start and 10,465 ms after swapping roles and joining late. The test
closed the guest's room TCP socket while paused and left the music link up.
Restoring the original ID, queue, position and player readiness took 1,221 ms
for MediaPlayer and 1,011 ms for Media3. Both played the two occurrences of
the repeated track in order. See the [fixture instructions](navidrome-fixture.md).

These two observations measure software recovery. Cellular handover, incoming
calls, physical screen locking, speaker and Bluetooth latency, and iOS 14
runtime behavior remain untested.

## Repeat the checks

Build from the repository root. Follow the [M1 recording procedure](../crates/lmp-cli/README.md#measure-two-machines-on-a-lan)
and [M2 capture and metrics procedure](media-clock.md#7-desync-canary-and-acceptance).
For this single-host setup, use the continuous fixture for both runs,
set `--output-device pipewire:host` and `--output-device pipewire:guest`
to the two mapped sink names and record their common stereo monitor.
Determine the first expected shared marker from the join timing. The
browser test creates its own sinks and needs a running PulseAudio-compatible service.

```sh
cargo build --locked --release -p lmp-cli --features pipewire-audio
python3.11 -B tools/m1_audio.py compare m1/capture.wav \
  --expect 6:21 --expect 22:54 --expect 90:653
python3.11 -B tools/m2_check.py m2/capture.wav --room demo --first-marker 41 \
  --metrics-before m2/metrics-before.txt --metrics-after m2/metrics-after.txt \
  --host-log m2/host.log --guest-log m2/guest.log --check-continuity
LMP_BIN="$PWD/target/release/lmp" CHROME_BIN="${CHROME_BIN:?Set the Chrome path}" \
  bash tools/test_web_browser.sh --audio-fallback
```
